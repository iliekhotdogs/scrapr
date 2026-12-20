//! Caption files as timestamped segments.
//!
//! yt-dlp hands over captions as YouTube's `json3` or as WebVTT. Both are
//! read into the same list of segments.

use serde::Serialize;
use serde_json::Value;

/// One caption line: when it starts, how long it shows, what it says.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Segment {
    /// Seconds from the start of the video.
    pub start: f64,
    pub duration: f64,
    pub text: String,
}

fn tidy(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn round_ms(seconds: f64) -> f64 {
    (seconds * 1000.0).round() / 1000.0
}

/// Read YouTube's `json3` caption format.
pub fn parse_json3(content: &str) -> Result<Vec<Segment>, String> {
    let root: Value =
        serde_json::from_str(content).map_err(|e| format!("the caption file is not JSON: {e}"))?;
    let events = root
        .get("events")
        .and_then(Value::as_array)
        .ok_or("the caption file has no `events` list")?;
    let mut out = Vec::new();
    for event in events {
        let Some(segs) = event.get("segs").and_then(Value::as_array) else {
            continue;
        };
        let text: String = segs
            .iter()
            .filter_map(|s| s.get("utf8").and_then(Value::as_str))
            .collect();
        let text = tidy(&text);
        if text.is_empty() {
            // Speech-recognition tracks use empty events as line breaks.
            continue;
        }
        let start = event.get("tStartMs").and_then(Value::as_f64).unwrap_or(0.0) / 1000.0;
        let duration = event
            .get("dDurationMs")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            / 1000.0;
        out.push(Segment {
            start: round_ms(start),
            duration: round_ms(duration),
            text,
        });
    }
    Ok(out)
}

/// `HH:MM:SS.mmm` or `MM:SS.mmm` as seconds.
fn vtt_time(stamp: &str) -> Option<f64> {
    let stamp = stamp.trim().replace(',', ".");
    let parts: Vec<&str> = stamp.split(':').collect();
    let (h, m, s) = match parts.as_slice() {
        [h, m, s] => (h.parse::<f64>().ok()?, m.parse::<f64>().ok()?, *s),
        [m, s] => (0.0, m.parse::<f64>().ok()?, *s),
        _ => return None,
    };
    Some(h * 3600.0 + m * 60.0 + s.parse::<f64>().ok()?)
}

/// Remove `<c>`, `<00:00:01.000>`, `<v Speaker>` and friends, and decode
/// the few entities WebVTT allows.
fn strip_vtt_markup(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_tag = false;
    for ch in line.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    let out = out
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&lrm;", "")
        .replace("&rlm;", "")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    tidy(&out)
}

struct Cue {
    start: f64,
    end: f64,
    lines: Vec<String>,
}

fn vtt_cues(content: &str) -> Vec<Cue> {
    let mut cues = Vec::new();
    let mut lines = content.lines().map(|l| l.trim_end_matches('\r')).peekable();
    while let Some(line) = lines.next() {
        let Some((from, rest)) = line.split_once("-->") else {
            continue;
        };
        let to = rest.split_whitespace().next().unwrap_or("");
        let (Some(start), Some(end)) = (vtt_time(from), vtt_time(to)) else {
            continue;
        };
        let mut text = Vec::new();
        while let Some(next) = lines.peek() {
            // Only a truly empty line ends a cue: speech-recognition tracks
            // contain lines holding a single space.
            if next.is_empty() {
                break;
            }
            // A missing blank line before the next cue.
            if next.contains("-->") {
                break;
            }
            let cleaned = strip_vtt_markup(next);
            if !cleaned.is_empty() {
                text.push(cleaned);
            }
            lines.next();
        }
        cues.push(Cue {
            start,
            end,
            lines: text,
        });
    }
    cues
}

/// Read WebVTT captions.
///
/// YouTube's speech-recognition tracks "roll": every cue repeats the line
/// before it and adds one. Those repeats are removed so each line appears
/// once, at the time it was first shown.
pub fn parse_vtt(content: &str) -> Vec<Segment> {
    let cues: Vec<Cue> = vtt_cues(content)
        .into_iter()
        .filter(|c| !c.lines.is_empty())
        .collect();
    let repeats = cues
        .windows(2)
        .filter(|w| w[1].lines.first() == w[0].lines.last())
        .count();
    let rolling = cues.len() >= 3 && repeats * 2 > cues.len() - 1;

    let mut out = Vec::new();
    let mut previous: &[String] = &[];
    for cue in &cues {
        let fresh: Vec<&str> = if rolling {
            cue.lines
                .iter()
                .filter(|l| !previous.contains(l))
                .map(String::as_str)
                .collect()
        } else {
            cue.lines.iter().map(String::as_str).collect()
        };
        previous = &cue.lines;
        if fresh.is_empty() {
            continue;
        }
        out.push(Segment {
            start: round_ms(cue.start),
            duration: round_ms((cue.end - cue.start).max(0.0)),
            text: fresh.join(" "),
        });
    }
    out
}

/// Read a caption file by its extension.
pub fn parse_captions(extension: &str, content: &str) -> Result<Vec<Segment>, String> {
    match extension.to_ascii_lowercase().as_str() {
        "json3" => parse_json3(content),
        "vtt" => Ok(parse_vtt(content)),
        other => Err(format!("unsupported caption format `{other}`")),
    }
}

/// `1:02:03` or `2:03`.
pub fn timestamp(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// The spoken text of some segments, as one line.
pub fn join_text(segments: &[Segment]) -> String {
    segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json3_events_become_segments() {
        let content = r#"{
          "wireMagic": "pb3",
          "events": [
            {"tStartMs": 1200, "dDurationMs": 2160,
             "segs": [{"utf8": "All right, so here we are, in front of the\nelephants"}]},
            {"tStartMs": 5318, "dDurationMs": 2656, "segs": [{"utf8": "the cool thing"}]},
            {"tStartMs": 6000, "dDurationMs": 10, "aAppend": 1, "segs": [{"utf8": "\n"}]},
            {"tStartMs": 7000, "id": 1, "wpWinPosId": 1},
            {"tStartMs": 7974, "dDurationMs": 4642,
             "segs": [{"utf8": "really", "tOffsetMs": 0}, {"utf8": " really", "tOffsetMs": 400},
                      {"utf8": " long trunks", "tOffsetMs": 900}]}
          ]
        }"#;
        let segs = parse_json3(content).unwrap();
        assert_eq!(segs.len(), 3);
        assert_eq!(
            segs[0],
            Segment {
                start: 1.2,
                duration: 2.16,
                text: "All right, so here we are, in front of the elephants".into()
            }
        );
        assert_eq!(segs[2].text, "really really long trunks");
        assert_eq!(segs[2].start, 7.974);
    }

    #[test]
    fn broken_json3_is_an_error_not_an_empty_transcript() {
        assert!(parse_json3("not json").is_err());
        assert!(parse_json3("{}").is_err());
        assert_eq!(parse_json3(r#"{"events": []}"#).unwrap(), vec![]);
    }

    #[test]
    fn plain_vtt_keeps_every_cue() {
        let content = "WEBVTT\nKind: captions\nLanguage: en\n\n\
            00:00:01.200 --> 00:00:03.360\nAll right, so here we are, in front of the\nelephants\n\n\
            00:00:05.318 --> 00:00:07.974\nthe cool thing &amp; <i>more</i>\n\n\
            NOTE a comment\n\n\
            cue-id\n01:00:07.974 --> 01:00:12.616 align:start\nYes.\n\n\
            01:00:13.000 --> 01:00:14.000\nYes.\n";
        let segs = parse_vtt(content);
        assert_eq!(segs.len(), 4);
        assert_eq!(
            segs[0].text,
            "All right, so here we are, in front of the elephants"
        );
        assert_eq!(segs[0].start, 1.2);
        assert_eq!(segs[0].duration, 2.16);
        assert_eq!(segs[1].text, "the cool thing & more");
        assert_eq!(segs[2].start, 3607.974);
        // The same words said twice are two lines, not a duplicate.
        assert_eq!(segs[3].text, "Yes.");
    }

    #[test]
    fn rolling_speech_recognition_vtt_is_deduplicated() {
        let content = "WEBVTT\nKind: captions\nLanguage: en\n\n\
            00:00:00.160 --> 00:00:02.389 align:start position:0%\n \n\
            hello<00:00:00.320><c> everyone</c><00:00:00.640><c> welcome</c>\n\n\
            00:00:02.389 --> 00:00:02.399 align:start position:0%\nhello everyone welcome\n \n\n\
            00:00:02.399 --> 00:00:04.550 align:start position:0%\nhello everyone welcome\n\
            to<00:00:02.560><c> the</c><00:00:02.720><c> show</c>\n\n\
            00:00:04.550 --> 00:00:04.560 align:start position:0%\nto the show\n \n\n\
            00:00:04.560 --> 00:00:06.000 align:start position:0%\nto the show\n\
            today<00:00:04.800><c> we</c><00:00:05.000><c> begin</c>\n";
        let segs = parse_vtt(content);
        let texts: Vec<&str> = segs.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(
            texts,
            ["hello everyone welcome", "to the show", "today we begin"]
        );
        assert_eq!(segs[0].start, 0.16);
        assert_eq!(segs[1].start, 2.399);
        assert_eq!(
            join_text(&segs),
            "hello everyone welcome to the show today we begin"
        );
    }

    #[test]
    fn formats_are_chosen_by_extension() {
        assert!(parse_captions("srv3", "").is_err());
        assert_eq!(parse_captions("VTT", "WEBVTT\n").unwrap(), vec![]);
        assert!(
            parse_captions("json3", r#"{"events":[]}"#)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn timestamps_are_readable() {
        assert_eq!(timestamp(0.0), "0:00");
        assert_eq!(timestamp(65.9), "1:05");
        assert_eq!(timestamp(3723.0), "1:02:03");
        assert_eq!(timestamp(-4.0), "0:00");
    }
}
