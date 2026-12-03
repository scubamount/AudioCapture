//! Append-only presentation state. The journal retains every event in its original form.
use super::{Event, label};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct TextCursor {
    paragraph: Option<(String, u64, u64)>,
    gaps: BTreeMap<String, (String, u64)>,
}

fn short_stamp(frame: u64) -> String {
    let s = frame / 48000;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

impl TextCursor {
    pub(super) fn render(&mut self, event: &Event) -> String {
        match event {
            Event::Request(_) | Event::Skipped(_) | Event::Recording { .. } => {
                return String::new();
            }
            Event::Speech {
                row,
                text,
                speaker,
                segments,
                assignments,
            } => {
                self.gaps.remove(&row.source);
                if text.trim().is_empty() {
                    return String::new();
                }
                // Keep the detailed attribution when the provider or local adapter supplied it.
                if speaker.is_none()
                    && segments.iter().all(|s| s.speaker.is_none())
                    && assignments.is_empty()
                {
                    let start = segments.first().map_or(row.start_frame, |s| s.start_frame);
                    let end = segments.last().map_or(row.end_frame, |s| s.end_frame);
                    if let Some((source, first, last)) = &mut self.paragraph
                        && source == &row.source
                        && start >= *last
                        && start - *last <= 2 * 48000
                        && start.saturating_sub(*first) < 30 * 48000
                    {
                        *last = end;
                        return format!(" {}", text.trim());
                    }
                    let newline = if self.paragraph.is_some() { "\n" } else { "" };
                    self.paragraph = Some((row.source.clone(), start, end));
                    return format!(
                        "{newline}{} {}: {}",
                        short_stamp(start),
                        label(&row.source),
                        text.trim()
                    );
                }
            }
            Event::Gap { row, reason } => {
                let digest = format!("{:x}", Sha256::digest(reason.as_bytes()));
                let repeat = self
                    .gaps
                    .get(&row.source)
                    .is_some_and(|(prev, end)| prev == &digest && *end == row.start_frame);
                self.gaps
                    .insert(row.source.clone(), (digest, row.end_frame));
                if repeat {
                    return String::new();
                }
            }
            _ => {}
        }
        let newline = if self.paragraph.take().is_some() {
            "\n"
        } else {
            ""
        };
        format!("{newline}{}", event.render())
    }
}
