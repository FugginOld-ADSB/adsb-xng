//! Beast TCP client: read a remote feed (dump1090/readsb, port 30005) and
//! decode it into messages.

use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use xng_mode_adsb::{to_message, AdsbDecoder};
use xng_types::{AppInfo, Message, Provenance, StationIdentity};

pub(crate) struct Feed {
    decoder: AdsbDecoder,
    source: Provenance,
    /// Bytes of an unfinished frame.
    buf: Vec<u8>,
}

impl Feed {
    pub(crate) fn new(station: &str) -> Feed {
        Feed {
            // The sample rate only matters for IQ input, which is never fed here.
            decoder: AdsbDecoder::new(2_000_000.0).expect("2 MS/s is a supported rate"),
            source: Provenance {
                station: StationIdentity::new(station),
                app: AppInfo::xng(),
                sdr: None,
                channel: None,
            },
            buf: Vec::new(),
        }
    }

    /// Drop partial bytes (new connection), keeping the decoder state.
    pub(crate) fn reset(&mut self) {
        self.buf.clear();
    }

    pub(crate) fn push(&mut self, chunk: &[u8], now_secs: f64) -> Vec<Message> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        let mut at = 0;
        'frames: loop {
            let Some(skip) = self.buf[at..].iter().position(|&b| b == 0x1a) else {
                at = self.buf.len();
                break;
            };
            at += skip;
            let Some(&kind) = self.buf.get(at + 1) else { break };
            let len = match kind {
                b'1' => 2,
                b'2' => 7,
                b'3' => 14,
                0x1a => {
                    at += 2; // an escaped byte, not a frame start
                    continue;
                }
                _ => {
                    at += 1;
                    continue;
                }
            };
            // 6 timestamp bytes (unused), 1 signal byte, payload.
            let mut body = [0u8; 21];
            let mut end = at + 2;
            for slot in &mut body[..7 + len] {
                let Some(&b) = self.buf.get(end) else { break 'frames };
                if b == 0x1a {
                    match self.buf.get(end + 1) {
                        Some(0x1a) => end += 1,
                        Some(_) => {
                            at = end; // lone 0x1a: a new frame cut this one off
                            continue 'frames;
                        }
                        None => break 'frames,
                    }
                }
                *slot = b;
                end += 1;
            }
            at = end;
            let sig = body[6];
            let level = if sig == 0 { -50.0 } else { 20.0 * (f32::from(sig) / 255.0).log10() };
            // Mode A/C has a length `process_frame` rejects.
            for frame in self.decoder.process_frame(&body[7..7 + len], now_secs, level) {
                let mut msg = to_message(&frame, 1_090_000_000, self.source.clone());
                // Beast carries no noise floor, and its timestamp is not ours.
                msg.signal.noise_db = None;
                msg.signal.snr_db = None;
                msg.signal.rx_ticks_12mhz = None;
                out.push(msg);
            }
        }
        self.buf.drain(..at);
        out
    }
}

/// Feed `sink` from the Beast server at `addr`, reconnecting forever. A
/// connection that stays silent for `idle` is dropped.
pub(crate) async fn run(
    addr: String,
    station: String,
    idle: Duration,
    retry: Duration,
    mut sink: impl FnMut(Message) + Send,
) {
    let mut feed = Feed::new(&station);
    let clock = Instant::now();
    let mut chunk = [0u8; 4096];
    let mut warned = false;
    loop {
        let connect = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(&addr));
        let why = match connect.await {
            Ok(Ok(mut sock)) => {
                let mut live = false;
                loop {
                    match tokio::time::timeout(idle, sock.read(&mut chunk)).await {
                        Ok(Ok(0)) => break "closed by peer".to_owned(),
                        Ok(Ok(n)) => {
                            // Only data ends an outage: an accept alone proves nothing.
                            if !live {
                                tracing::info!(%addr, "Beast input connected");
                                (live, warned) = (true, false);
                            }
                            for msg in feed.push(&chunk[..n], clock.elapsed().as_secs_f64()) {
                                sink(msg);
                            }
                        }
                        Ok(Err(e)) => break e.to_string(),
                        Err(_) => break format!("no data for {idle:?}"),
                    }
                }
            }
            Ok(Err(e)) => e.to_string(),
            Err(_) => "connect timed out".to_owned(),
        };
        if !warned {
            tracing::warn!(%addr, "Beast input lost: {why}; retrying");
            warned = true;
        }
        tokio::time::sleep(retry).await;
        feed.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;
    use xng_types::MessageBody;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }
    fn wire(kind: u8, sig: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0x1a, kind];
        for &b in [0u8; 6].iter().chain([sig].iter()).chain(payload) {
            out.push(b);
            if b == 0x1a {
                out.push(0x1a);
            }
        }
        out
    }
    fn pair(sig: u8) -> Vec<u8> {
        let mut v = wire(b'3', sig, &hex("8D40621D58C382D690C8AC2863A7"));
        v.extend(wire(b'3', sig, &hex("8D40621D58C386435CC412692AD6")));
        v
    }

    #[test]
    fn decodes_a_pair_split_across_reads() {
        let mut feed = Feed::new("T");
        let got: Vec<Message> = pair(255).iter().flat_map(|b| feed.push(&[*b], 1.0)).collect();
        assert_eq!(got.len(), 2);
        let MessageBody::ModeS { lat: Some(lat), .. } = &got[1].body else { panic!("no position") };
        assert!((lat - 52.266).abs() < 0.01, "{lat}");
        assert_eq!(got[1].signal.rssi_db, Some(0.0));
        assert_eq!((got[1].signal.noise_db, got[1].signal.snr_db), (None, None));
    }

    #[test]
    fn unescapes_0x1a_in_signal_and_payload() {
        let mut frame = hex("8D1A1A1A00000000000000000000");
        let parity = xng_dsp::checksum::mode_s_crc(&frame[..11]).to_be_bytes();
        frame[11..].copy_from_slice(&parity[1..]);
        let mut feed = Feed::new("T");
        let one = wire(b'3', 0x1a, &frame);
        let mut got = feed.push(&one, 0.0);
        got.extend(feed.push(&one, 1.0));
        assert_eq!(got.len(), 2);
        let MessageBody::ModeS { icao, .. } = &got[0].body else { panic!("not Mode S") };
        assert_eq!(icao.as_deref(), Some("1A1A1A"));
        assert!((got[0].signal.rssi_db.unwrap() - 20.0 * (26.0f32 / 255.0).log10()).abs() < 0.01);
    }

    #[test]
    fn resyncs_after_garbage_without_buffering_it() {
        let mut feed = Feed::new("T");
        assert!(feed.push(&b"MSG,3,1,1,40621D,1\r\n".repeat(50_000), 0.0).is_empty());
        assert!(feed.buf.len() < 64, "{}", feed.buf.len());
        let mut s = wire(b'1', 9, &[0x12, 0x34]); // Mode A/C: ignored
        s.extend(&wire(b'3', 9, &[0u8; 14])[..10]); // cut off by the next frame
        s.extend(pair(9));
        assert_eq!(feed.push(&s, 1.0).len(), 2);
    }

    #[tokio::test]
    async fn reconnects_after_silence_and_after_a_close() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(run(
            addr,
            "T".into(),
            Duration::from_millis(200),
            Duration::from_millis(20),
            move |m| {
                let _ = tx.send(m);
            },
        ));
        let accept = || async {
            tokio::time::timeout(Duration::from_secs(5), listener.accept()).await.unwrap().unwrap().0
        };
        let _silent = accept().await; // held open and mute: the idle timeout drops it
        let mut sock = accept().await;
        sock.write_all(&pair(9)).await.unwrap();
        for _ in 0..2 {
            tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        }
        drop(sock);
        accept().await;
        task.abort();
    }
}
