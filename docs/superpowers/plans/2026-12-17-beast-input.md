# Dashboard-only Beast Input Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Show the aircraft from a remote Beast feed on the xng web dashboard, behind a toggle, without forwarding them anywhere.

**Architecture:** A TCP client inside the dashboard task decodes Beast frames through a new frame entry point on `AdsbDecoder` and folds them into a second, separate `Dash` store. `/api/state` returns that store as `remote_aircraft`; the page joins it to the local list by ICAO when the toggle is on. The message bus never sees remote data.

**Tech Stack:** Rust (tokio), the existing single-file dashboard (Leaflet, plain JS). No new dependencies.

**Spec:** `docs/superpowers/specs/2026-12-17-beast-input-design.md`

## Global Constraints

- Work on branch `dev/beast-input`. Never commit on `master`. Do not push unless asked.
- Remote data must not reach the bus, Beast/SBS/MQTT or any feed, `/data/aircraft.json`, the GeoJSON/GPX/KML exports, the message log, message counts or emergency alerts.
- Names: CLI `--beast-in HOST:PORT`; station file `beast-in` under `[outputs]`; page label `Remote (Beast)`; API key `remote_aircraft`; browser storage key `xng.remote`.
- No desktop app feature, no address entry in the web page, one remote source.
- Files are LF in git (CRLF in this working copy through `core.autocrlf`). Edit in place; never rewrite a whole file's line endings.
- Commit messages end with `Co-Authored-By: Claude Sonnet 5.5 <noreply@anthropic.com>`.
- **Running cargo:** this machine has no Rust toolchain; use Docker from Git Bash at the repo root. Below, `XT <args>` means:

```bash
MSYS_NO_PATHCONV=1 docker run --rm -v "$(pwd -W):/src" -v xng-target:/target \
  -v xng-cargo:/usr/local/cargo/registry -e CARGO_TARGET_DIR=/target -w /src xng-test <args>
```

## Review Focus

1. A frame from the network whose length does not match its downlink format (7 bytes claiming DF17): ignored, never a panic. (Task 1)
2. The Pi is off, reboots, or vanishes without closing the connection: xng keeps running and reconnects. (Task 2)
3. The address points at something that is not Beast (for example SBS on 30003), or the stream is joined mid-frame: no panic, no growing buffer, resync. (Task 2)
4. `--beast-in` without `--http`: a warning, not silence. (Task 3)
5. An aircraft heard by both stations: one row, local values win, the Pi fills gaps; unticked shows local only. (Task 4)

---

### Task 1: Frame entry point on the ADS-B decoder

**Files:**
- Modify: `crates/xng-mode-adsb/src/lib.rs`
- Modify: `crates/xng-mode-adsb/src/demod.rs:188` (`validator` becomes `pub(crate)`)

**Interfaces:**
- Produces: `AdsbDecoder::process_frame(&mut self, bytes: &[u8], now_secs: f64, level_dbfs: f32) -> Vec<frame::AdsbFrame>`. `now_secs` is any monotonic clock in seconds. Returns zero, one, or two frames (a first sighting is held until a second confirms it).

- [ ] **Step 1: Build the test image and record the baseline**

```bash
docker build -t xng-test - <<'EOF'
FROM rust:bookworm
RUN apt-get update && apt-get install -y --no-install-recommends libsoapysdr-dev pkg-config libssl-dev libclang-dev clang cmake python3 curl
EOF
```

Run: `XT cargo test --workspace --no-fail-fast 2>&1 | grep -E 'test result: FAILED|^error|FAILED|panicked' | head -30`
Expected: no output. If tests already fail, note their names; they are the baseline, not yours to fix.

- [ ] **Step 2: Write the failing tests** in `mod tracker_tests` of `lib.rs`

```rust
    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }
    const EVEN_HEX: &str = "8D40621D58C382D690C8AC2863A7";
    const ODD_HEX: &str = "8D40621D58C386435CC412692AD6";

    #[test]
    fn process_frame_resolves_a_position_from_an_even_odd_pair() {
        let mut dec = AdsbDecoder::new_live(2_000_000.0).unwrap();
        assert!(dec.process_frame(&hex(EVEN_HEX), 0.0, -10.0).is_empty());
        let got = dec.process_frame(&hex(ODD_HEX), 1.0, -10.0);
        assert_eq!(got.len(), 2);
        let (lat, lon) = got[1].position.expect("position");
        assert!((lat - 52.266).abs() < 0.01 && (lon - 3.939).abs() < 0.01, "{lat} {lon}");
    }

    #[test]
    fn process_frame_ignores_bad_parity_and_wrong_lengths() {
        let mut dec = AdsbDecoder::new_live(2_000_000.0).unwrap();
        let mut bad = hex(EVEN_HEX);
        bad[5] ^= 0xFF;
        // Seven bytes claiming DF17, with parity that checks out.
        let mut short = hex("8D40621D000000");
        let parity = xng_dsp::mode_s_crc(&short[..4]).to_be_bytes();
        short[4..].copy_from_slice(&parity[1..]);
        for f in [bad, short, vec![], vec![0x8D]] {
            assert!(dec.process_frame(&f, 0.0, -10.0).is_empty());
            assert!(dec.process_frame(&f, 0.1, -10.0).is_empty());
        }
    }
```

- [ ] **Step 3: Run to verify they fail**

Run: `XT cargo test -p xng-mode-adsb process_frame`
Expected: FAIL to compile, no method `process_frame`.

- [ ] **Step 4: Implement `process_frame`**

- Move the per-frame position block of `process()` into `fn locate(&mut self, f: &mut frame::AdsbFrame, now: f64)` and call it from both paths.
- Reject unless `bytes.len()` is 14 when `bytes[0] & 0x80 != 0` (DF 16 and up) and 7 otherwise.
- Feed `self.demod.validator.validate(bytes, level_dbfs, pos)`. `pos` is a per-decoder frame counter times 16, so two network frames always count as two sightings.
- Return the drained `validator.released` frames first, then the returned frame, each passed through `locate`.

- [ ] **Step 5: Run to verify they pass**

Run: `XT cargo test -p xng-mode-adsb`
Expected: `test result: ok`, both new tests listed, nothing failed.

- [ ] **Step 6: Commit**

```bash
git add crates/xng-mode-adsb/src
git commit -m "feat(adsb): decode already-demodulated Mode S frames"
```

---

### Task 2: Beast feed reader

**Files:**
- Create: `src/outputs/beast_in.rs` (tests in the same file)
- Modify: `src/outputs/mod.rs` (`pub mod beast_in;`)

**Interfaces:**
- Consumes: `AdsbDecoder::process_frame` (Task 1), `xng_mode_adsb::to_message`.
- Produces:
  - `pub(crate) struct Feed`, with `Feed::new(station: &str) -> Feed`, `push(&mut self, chunk: &[u8], now_secs: f64) -> Vec<Message>`, `reset(&mut self)` (drops partial bytes, keeps decoder state), field `buf: Vec<u8>`.
  - `pub(crate) async fn run(addr: String, station: String, idle: Duration, retry: Duration, sink: impl FnMut(Message) + Send)` which never returns.

- [ ] **Step 1: Write the failing tests**

```rust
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
        let parity = xng_dsp::mode_s_crc(&frame[..11]).to_be_bytes();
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
```

- [ ] **Step 2: Run to verify they fail**

Run: `XT cargo test -p xng beast_in`
Expected: FAIL to compile, `Feed` and `run` not found.

- [ ] **Step 3: Implement `Feed` and `run`**

- Framing: `0x1a`, type (`'1'` 2-byte payload, `'2'` 7, `'3'` 14), 6 timestamp bytes, 1 signal byte, payload. `0x1a` inside the body is doubled. A lone `0x1a` inside a body starts a new frame. Other types and Mode A/C are skipped. After `push`, `buf` holds only an unfinished frame. The timestamp is not used.
- Message: `to_message(&frame, 1_090_000_000, Provenance { station: StationIdentity::new(station), app: AppInfo::xng(), sdr: None, channel: None })`, then set `signal.noise_db`, `snr_db`, `rx_ticks_12mhz` to `None`.
- Level: `20 * log10(sig / 255)` dBFS; `sig == 0` gives `-50.0`.
- `run`: connect, then read with `tokio::time::timeout(idle, ..)`. On connect error, timeout, error or EOF, sleep `retry`, `reset()`, reconnect. `now_secs` comes from one `Instant` started with the task. Log `tracing::warn!` once per outage and `info!` on connect.

- [ ] **Step 4: Run to verify they pass**

Run: `XT cargo test -p xng beast_in`
Expected: 4 passed.

- [ ] **Step 5: Commit**

```bash
git add src/outputs/beast_in.rs src/outputs/mod.rs
git commit -m "feat: read and decode a remote Beast feed"
```

---

### Task 3: Separate dashboard store and the `--beast-in` setting

**Files:**
- Modify: `src/outputs/http.rs` (`Dash`, `snapshot_value`, `run`)
- Modify: `src/runtime.rs` (`OutputConfig`, `spawn_outputs` at 1715)
- Modify: `src/main.rs` (`OutputOpts` near 332, constructions at 502 and 1069)
- Modify: `src/commands/station.rs` (`OutputsToml`, construction at 464)
- Modify: `src/commands/extern_cmd.rs` (209 and 542), `src/commands/scan.rs:796`, `src/commands/survey.rs:522`, `src/engine.rs:331`, `src/outputs/sonde/mod.rs:585`, `desktop/src-tauri/src/request.rs:219`
- Modify: `README.md` (near 788), `contrib/station.example.toml` (near 17)

**Interfaces:**
- Consumes: `beast_in::run` (Task 2).
- Produces:
  - `OutputConfig.beast_in: Option<String>`, `OutputsToml.beast_in: Option<String>`.
  - `http::run(rx, addr, station, sessions, map, beast_in: Option<String>)`.
  - `/api/state` field `remote_aircraft`: `null` without a feed, else an array shaped like `aircraft`.

- [ ] **Step 1: Write the failing tests**

In `src/outputs/http.rs` tests:

```rust
    #[test]
    fn remote_aircraft_reach_only_the_remote_list() {
        assert!(snapshot_value(&mut Dash::default(), true)["remote_aircraft"].is_null());
        let mut d = Dash { remote: Some(Box::default()), ..Dash::default() };
        let m = msg(
            Mode::Adsb,
            MessageBody::ModeS {
                df: 17,
                icao: Some("40621D".into()),
                callsign: None,
                altitude_ft: Some(38000),
                squawk: Some("7700".into()),
                lat: Some(52.26),
                lon: Some(3.93),
                speed_kt: None,
                speed_type: None,
                track_deg: None,
                vertical_rate_fpm: None,
                comm_b: None,
                adsb_status: None,
            },
        );
        update_remote(&mut d, &m);
        let snap = snapshot_value(&mut d, true);
        assert_eq!(snap["remote_aircraft"][0]["icao"], "40621D");
        for k in ["aircraft", "messages", "alerts"] {
            assert_eq!(snap[k], json!([]), "{k}");
        }
        assert_eq!(snap["totals"], json!({}));
        for out in [aircraft_json(&d, None), export_geojson(&d), export_gpx(&d), export_kml(&d)] {
            assert!(!out.to_uppercase().contains("40621D"), "{out}");
        }
    }
```

In `src/commands/station.rs` tests:

```rust
    #[test]
    fn parses_beast_in() {
        let t: OutputsToml = toml::from_str(r#"beast-in = "pi.local:30005""#).unwrap();
        assert_eq!(t.beast_in.as_deref(), Some("pi.local:30005"));
    }
```

- [ ] **Step 2: Run to verify they fail**

Run: `XT cargo test -p xng -- remote_aircraft parses_beast_in`
Expected: FAIL to compile, no field `remote` / `beast_in`.

- [ ] **Step 3: Implement**

- `Dash.remote: Option<Box<Dash>>`; `fn update_remote(d: &mut Dash, m: &Message)` calls the existing `update` on it.
- Move the aircraft and `ac_index` expiry in `snapshot_value` into `fn expire_aircraft(d: &mut Dash, cutoff: u64)` and apply it to both stores.
- `run`: when `beast_in` is set, set `remote`, spawn `beast_in::run(addr, station, 90 s, 5 s, sink)` with a sink that locks the state and calls `update_remote`, and abort that task when the bus loop ends.
- `--beast-in` doc comment: `Show a remote Beast feed (HOST:PORT) on the web dashboard only; needs --http. Never forwarded to any output`.
- In `spawn_outputs` and in `extern_cmd`'s output spawner, when `beast_in` is set and `http` is not: `tracing::warn!("beast-in needs the web dashboard (--http): Beast input ignored")`.
- Every other construction site passes `beast_in: None`, except those that copy from options (`main.rs:502`, `station.rs`).
- README and example config: one line each, showing `--beast-in pi.local:30005` / `beast-in = "pi.local:30005"` and "dashboard display only".

- [ ] **Step 4: Run to verify they pass**

Run: `XT cargo test --workspace --no-fail-fast 2>&1 | grep -E 'test result: FAILED|^error|FAILED|panicked' | head -30`
Expected: nothing beyond the Task 1 baseline.

Run: `grep -c 'beast_in' desktop/src-tauri/src/request.rs`
Expected: `1` (the desktop crate is not built here; CI builds it).

- [ ] **Step 5: Commit**

```bash
git add src README.md contrib/station.example.toml desktop/src-tauri/src/request.rs
git commit -m "feat: --beast-in shows a remote Beast feed on the dashboard only"
```

---

### Task 4: Dashboard toggle

**Files:**
- Modify: `src/outputs/assets/dashboard.html` (layers near 2070, `buildLayerControl`, `overlayadd overlayremove` handler, `render`)

**Interfaces:**
- Consumes: `/api/state` `remote_aircraft` (Task 3).
- Produces: `function withRemote(local, remote)` at top level, closing brace in column 1.

- [ ] **Step 1: Write the check and see it fail**

```bash
node -e '
const h=require("fs").readFileSync("src/outputs/assets/dashboard.html","utf8").replace(/\r/g,"");
const withRemote=eval("("+h.match(/^function withRemote\([\s\S]*?^}/m)[0]+")");
const out=withRemote(
  [{id:"A",icao:"AAA111",alt:100},{id:"T",reg:"N1"}],
  [{id:"AAA111",icao:"AAA111",alt:999,lat:1},{id:"BBB222",icao:"BBB222"}]);
require("assert").deepStrictEqual(out,
  [{id:"A",icao:"AAA111",alt:100,lat:1},{id:"T",reg:"N1"},{id:"BBB222",icao:"BBB222",remote:true}]);
console.log("ok")'
```

Expected: TypeError (no `withRemote` to match).

- [ ] **Step 2: Implement**

- `withRemote`: local rows in order, each overlaid on the remote row with the same `icao` (`{ ...remote, ...local }`); unmatched remote rows appended with `remote: true`.
- `const remoteLayer = L.layerGroup();` (empty, like `trailLayer`) and `let showRemote = localStorage.getItem('xng.remote') !== '0';`
- `buildLayerControl`: when `s.remote_aircraft` is not null, add overlay `'<i class="lyr-ic">📥</i>Remote (Beast)'` (added to the map if `showRemote`), and include that condition in the `Flights` overlay test.
- Overlay handler: a `remoteLayer` branch like the `trailLayer` one (update `showRemote`, store `'1'`/`'0'`, `render()`, return).
- `render`: when `showRemote` and `state.remote_aircraft`, `s` is `{ ...state, aircraft: withRemote(state.aircraft, state.remote_aircraft) }`, so map, list and count all follow.
- Aircraft popup: row `['feed', a.remote ? 'remote (Beast)' : null]`.

- [ ] **Step 3: Run the check**

Run: the command from Step 1.
Expected: `ok`

- [ ] **Step 4: End-to-end smoke test with a fake feed**

Save as `smoke.sh` in the session scratchpad, then run
`MSYS_NO_PATHCONV=1 docker run --rm -i -v "$(pwd -W):/src" -v xng-target:/target -v xng-cargo:/usr/local/cargo/registry -e CARGO_TARGET_DIR=/target -w /src xng-test bash -s < <scratchpad>/smoke.sh`

```bash
set -e
cargo build -q
python3 - <<'EOF' &
import socket, time
s = socket.socket(); s.bind(("127.0.0.1", 30005)); s.listen()
c, _ = s.accept()
for _ in range(15):
    for f in ("8D40621D58C382D690C8AC2863A7", "8D40621D58C386435CC412692AD6"):
        c.sendall(b"\x1a3" + bytes(6) + b"\xff" + bytes.fromhex(f))
    time.sleep(1)
EOF
sleep 1
sleep 12 | /target/debug/xng extern --format acarsdec --http 127.0.0.1:8080 --beast-in 127.0.0.1:30005 >/dev/null 2>&1 &
sleep 5
curl -s '127.0.0.1:8080/api/state?messages=0' | python3 -c 'import sys,json; s=json.load(sys.stdin); print([a["icao"] for a in s["remote_aircraft"]], s["aircraft"])'
```

Expected: `['40621D'] []`

- [ ] **Step 5: Commit**

```bash
git add src/outputs/assets/dashboard.html
git commit -m "feat(dashboard): toggle for remote Beast aircraft"
```

---

### Task 5: Review, then check against the real Pi

- [ ] **Step 1:** `reviewer` agent (opus) on `git diff master...dev/beast-input`, with the spec and the Review Focus list. Fix what it finds.
- [ ] **Step 2:** Ask Joe where xng runs and how a `dev` build gets there. Nothing about either host is known yet.
- [ ] **Step 3:** Joe starts xng there with `--http` and `--beast-in <pi-address>:30005`. One command block at a time, each with its pass condition.
- [ ] **Step 4:** Pass when the Pi's aircraft appear on the map, unticking `Remote (Beast)` hides the Pi-only ones, ticking restores them, and the choice survives a page reload. The task stays open until Joe confirms.
