use serde::Serialize;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

const TAIL_BYTES: u64 = 1024 * 1024;
const MAX_ROWS: usize = 100;

#[derive(Debug, Serialize)]
pub(crate) struct Event {
    utc: String,
    sid: String,
    kind: &'static str,
    metrics: Vec<(&'static str, u64)>,
}

fn read_event(line: &str) -> Option<Event> {
    let (utc, rest) = line.split_once(' ')?;
    if !(20..=35).contains(&utc.len())
        || !utc.ends_with('Z')
        || !utc.bytes().all(|b| b.is_ascii_digit() || b"-:T.Z".contains(&b))
    {
        return None;
    }
    let (level, message) = rest.trim_start().split_once(' ')?;
    if level != "INFO" && level != "WARN" {
        return None;
    }
    let message = message.strip_prefix("uulite::host: ")?;
    let peer = message.starts_with("peer video stats (sid=");
    let (sid, kind, metrics) = if let Some(stats) = message.strip_prefix("host video stats (sid=")
        .or_else(|| message.strip_prefix("peer video stats (sid=")) {
        let (sid, fields) = stats.split_once("): ")?;
        // Reconstruct the displayed payload; no free-form log text reaches the UI.
        let keys: &[(&str, &str)] = if peer { &[
            ("up_loss", "%"), ("up_sent", ""), ("reverse_loss", "%"), ("reverse_sent", ""),
            ("rx", ""), ("decoded", ""), ("presented", ""), ("decode_us", ""), ("present_us", ""),
            ("age", "ms"),
        ] } else { &[
            ("rtt", "ms"), ("base", "ms"), ("live_kbps", ""),
            ("subscriber_q_max", "ms"), ("ack_wait_max", "ms"),
            ("fec_loss", "%"), ("sent", ""), ("lost_total", ""),
        ] };
        let metrics: Vec<_> = keys.iter().filter_map(|&(key, unit)| {
            let value = fields.split_ascii_whitespace().find_map(|field| {
                let (name, value) = field.split_once('=')?;
                (name == key).then_some(value)
            })?.strip_suffix(unit)?.parse::<u64>().ok()?;
            Some((key, value))
        }).collect();
        if metrics.is_empty() { return None; }
        (sid, if peer { "receiver" } else { "video" }, metrics)
    } else if let Some(session) = message.strip_prefix("session ") {
        let split = session.find([' ', ':'])?;
        let (sid, action) = session.split_at(split);
        let kind = if action.starts_with(" started for '") {
            "started"
        } else if action.starts_with(": client disconnected cleanly (") {
            "disconnected"
        } else if action.starts_with(" ended:") {
            "error"
        } else {
            return None;
        };
        (sid, kind, Vec::new())
    } else {
        return None;
    };
    Some(Event { utc: utc.to_owned(), sid: sid.parse::<u64>().ok()?.to_string(), kind, metrics })
}

pub(crate) fn read_recent(path: &Path) -> io::Result<Vec<Event>> {
    let mut file = File::open(path)?;
    let offset = file.metadata()?.len().saturating_sub(TAIL_BYTES - 1);
    if offset > 0 {
        file.seek(SeekFrom::Start(offset - 1))?;
    }
    let mut bytes = Vec::new();
    file.take(TAIL_BYTES).read_to_end(&mut bytes)?;
    Ok(collect_events(&bytes, offset > 0))
}

fn collect_events(bytes: &[u8], truncated: bool) -> Vec<Event> {
    let mut rows = VecDeque::new();
    let mut lines = bytes.split_inclusive(|&b| b == b'\n');
    if truncated { lines.next(); }
    for raw in lines {
        // The last line might be in the process of being written.
        let Some(raw) = raw.strip_suffix(b"\n") else { break; };
        let Ok(line) = std::str::from_utf8(raw) else { continue; };
        if let Some(event) = read_event(line.trim_end_matches('\r')) {
            if rows.len() == MAX_ROWS { rows.pop_front(); }
            rows.push_back(event);
        }
    }
    rows.into_iter().rev().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_feedback_only_parses_numeric_fields() {
        let raw = "2026-12-21T07:24:36.100Z  INFO uulite::host: peer video stats (sid=219): up_loss=95% reverse_loss=2% decoded=11 presented=10 rx=12 age=305ms extra=private";
        let evt = read_event(raw).unwrap();
        assert_eq!(evt.kind, "receiver");
        assert_eq!(evt.metrics, [("up_loss",95),("reverse_loss",2),("rx",12),("decoded",11),("presented",10),("age",305)]);
    }

    #[test]
    fn accepts_incoming_diagnostics_only_and_drops_private_text() {
        let raw = concat!(
            "2026-12-18T11:10:06.100Z  INFO uulite::host: session 7 started for 'private peer'\r\n",
            "2026-12-18T11:10:11.100Z  INFO uulite::host: host video stats (sid=7): sent=301 live_kbps=2295 ack_wait_max=141ms rtt=93ms base=85ms fec_loss=8% ignored=private\n",
            "2026-12-18T11:10:12.100Z  INFO uulite::viewer: host video stats (sid=8): sent=301\n",
            "2026-12-18T11:10:13.100Z  INFO uulite::host: incoming QUIC connection from private-IP (sid=9)\n",
            "2026-12-18T11:10:14.100Z  WARN uulite::host: session 7 ended: private error\n",
            "2026-12-18T11:10:15.100Z  INFO uulite::host: host video stats (sid=9): rtt=10ms",
        );
        let rows = collect_events(raw.as_bytes(), false);
        assert_eq!(rows.iter().map(|r| r.kind).collect::<Vec<_>>(), ["error", "video", "started"]);
        assert!(rows.iter().all(|r| r.sid == "7"));
        assert_eq!(rows[1].metrics[0], ("rtt", 93));
        assert!(rows[1].metrics.contains(&("ack_wait_max", 141)));
        assert!(!serde_json::to_string(&rows).unwrap().contains("private"));
    }

    #[test]
    fn keeps_latest_rows_in_display_order() {
        let raw = (1..=120).map(|sid| format!(
            "2026-12-18T11:10:06.100Z  INFO uulite::host: session {sid} started for 'test'\n"
        )).collect::<String>();
        let rows = collect_events(raw.as_bytes(), true);
        assert_eq!(rows.len(), MAX_ROWS);
        assert_eq!(rows[0].sid, "120");
        assert_eq!(rows[MAX_ROWS - 1].sid, "21");
        let raw = b"2026-12-18T11:10:06.100Z  INFO uulite::host: session 1 started for 'test'\n";
        assert!(collect_events(raw, true).is_empty());
    }
}
