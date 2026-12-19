# Dashboard-only Beast input

Size: small change.

## Intent

An adsb-monitor on a Pi serves Beast data on port 30005. Show its aircraft on
the xng web dashboard, behind a toggle. Display only.

## Goals

- `--beast-in HOST:PORT` (station file: `beast-in` under `[outputs]`, beside
  `http`) makes the dashboard connect to the Pi and decode its Mode S frames.
- A "Remote (Beast)" checkbox in the map's layer control shows or hides those
  aircraft on the map and in the list. The browser remembers the choice.

## Non-goals

- No forwarding: not to Beast out, SBS, MQTT, any feed, `/data/aircraft.json`,
  or the GeoJSON/GPX/KML exports.
- No desktop app support, no setting the address from the web page, no more
  than one remote source.
- No Beast-only mode: xng is already running a session with `--http`.

## Approaches

- **A. Dashboard-only input (chosen).** Remote data is viewable and goes
  nowhere else. Needs a Beast reader and a frame entry point in the decoder.
- **B. Full input on the message bus.** Can be forwarded later, but every
  output must learn to skip it; one miss re-publishes the Pi's data.
- **C. Fetch the Pi's `aircraft.json`.** No frame decoding, but it is not
  Beast, and it is unknown whether the Pi serves it.

## Design

- **Reader:** TCP client inside the dashboard task. Unescapes Beast framing,
  takes 7- and 14-byte Mode S frames, ignores Mode A/C. Reconnects after a
  drop.
- **Decode:** a new entry point in `xng-mode-adsb` that takes frame bytes and
  applies the same parity check and position tracking as local reception.
- **Store:** remote aircraft live in their own dashboard store, never merged
  into the local one, so no output can pick them up. `/api/state` returns
  them as `remote_aircraft`.
- **Page:** with the box ticked, remote aircraft are drawn with the local
  ones, joined by ICAO address. Position (lat, lon, trail) and altitude come
  from whichever side updated the position more recently; ties and every
  other field are local-wins, and remote values fill gaps. Unticked, the page
  shows only what xng received itself. The connection stays up.
- **Aircraft only:** remote frames do not appear in the message log, message
  counts or emergency alerts.

## Left to the builder

Reconnect interval, internal names, how the page marks a remote aircraft.

## Done when

- Tests cover: Beast unescaping (including `0x1a` and frames split across
  reads), a position resolved from an even/odd pair, and remote aircraft
  being absent from `aircraft.json` and the exports.
- Checked against the real Pi feed: its aircraft appear, the checkbox hides
  and restores them.
