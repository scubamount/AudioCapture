#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SourceInput {
    pub(super) id: String,
    pub(super) name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CoverageInput {
    pub(super) source_id: String,
    pub(super) state: String,
    pub(super) error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SourceDetail {
    name: String,
    status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RecordingHealth {
    state: String,
    source_count: Option<usize>,
    complete_count: Option<usize>,
    source_details: Option<Vec<SourceDetail>>,
}

pub(super) fn project(
    window_state: &str,
    sources: Option<Vec<SourceInput>>,
    coverage: Option<Vec<CoverageInput>>,
) -> RecordingHealth {
    let state = window_state_label(window_state).to_string();
    let source_count = sources.as_ref().map(Vec::len);
    let complete_count = match (&sources, &coverage) {
        (Some(sources), Some(coverage)) => Some(
            sources
                .iter()
                .filter(|source| {
                    coverage
                        .iter()
                        .find(|row| row.source_id == source.id)
                        .is_some_and(|row| row.state == "complete")
                })
                .count(),
        ),
        _ => None,
    };
    let source_details = sources.map(|sources| {
        sources
            .into_iter()
            .map(|source| {
                let status = match &coverage {
                    None => "Coverage unavailable".to_string(),
                    Some(rows) => match rows.iter().find(|row| row.source_id == source.id) {
                        None => "Coverage unknown (no coverage record)".to_string(),
                        Some(row) => match row.error.as_deref().filter(|value| !value.is_empty()) {
                            Some(error) => format!("{}: {error}", coverage_state_label(&row.state)),
                            None => coverage_state_label(&row.state).to_string(),
                        },
                    },
                };
                SourceDetail {
                    name: source.name,
                    status,
                }
            })
            .collect()
    });
    RecordingHealth {
        state,
        source_count,
        complete_count,
        source_details,
    }
}

impl RecordingHealth {
    pub(super) fn state_label(&self) -> &str {
        &self.state
    }

    pub(super) fn coverage_label(&self) -> String {
        match (self.source_count, self.complete_count) {
            (Some(0), Some(_)) => "No sources recorded".to_string(),
            (Some(total), Some(complete)) => {
                format!(
                    "{complete} of {total} {} complete",
                    if total == 1 { "source" } else { "sources" }
                )
            }
            (Some(total), None) => format!(
                "Source coverage unavailable ({total} known {})",
                if total == 1 { "source" } else { "sources" }
            ),
            (None, _) => "Source coverage unavailable".to_string(),
        }
    }

    pub(super) fn row_text(&self, title: &str, duration: &str) -> String {
        format!(
            "{title}; {}; {}; {duration}",
            self.state_label(),
            self.coverage_label()
        )
    }

    pub(super) fn source_detail_text(&self) -> String {
        let mut lines = vec![format!(
            "{} · {}",
            self.state_label(),
            self.coverage_label()
        )];
        match &self.source_details {
            None => lines.push("Source details unavailable".to_string()),
            Some(sources) if sources.is_empty() => lines.push("No sources recorded".to_string()),
            Some(sources) => lines.extend(
                sources
                    .iter()
                    .map(|source| format!("{} — {}", source.name, source.status)),
            ),
        }
        lines.join("\r\n")
    }
}

fn window_state_label(state: &str) -> &'static str {
    match state {
        "recording" => "Recording",
        "complete" => "Complete",
        "partial" => "Partial",
        "failed" => "Failed",
        _ => "Unknown",
    }
}

fn coverage_state_label(state: &str) -> &'static str {
    match state {
        "pending" => "Pending",
        "running" => "Running",
        "complete" => "Complete",
        "partial" => "Partial",
        "silent" => "Silent",
        "source_ended" => "Source ended",
        "device_lost" => "Device lost",
        "ambiguous" => "Ambiguous",
        "failed" => "Failed",
        _ => "Unknown",
    }
}
