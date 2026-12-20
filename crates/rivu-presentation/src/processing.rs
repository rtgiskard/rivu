use rivu_protocol::model::{GraphNodeKind, ProcessingPhase};

pub fn node_kind_key(kind: &GraphNodeKind) -> &'static str {
    match kind {
        GraphNodeKind::Source => "processing-source",
        GraphNodeKind::Equalizer { .. } => "processing-equalizer",
        GraphNodeKind::Denoise { .. } => "processing-restoration",
        GraphNodeKind::Speech { .. } => "processing-speech",
        GraphNodeKind::Separate { .. } => "processing-separation",
        GraphNodeKind::Mix { .. } => "processing-mix",
        GraphNodeKind::Output => "processing-graph-output",
    }
}

/// Shared localization key for task and graph-node processing stages.
pub fn phase_key(phase: ProcessingPhase) -> &'static str {
    match phase {
        ProcessingPhase::Queued => "processing-queued",
        ProcessingPhase::Rendering => "processing-rendering",
        ProcessingPhase::Processing => "processing-processing",
        ProcessingPhase::Complete => "processing-complete",
        ProcessingPhase::Cancelled => "processing-cancelled",
        ProcessingPhase::Failed => "processing-failed",
    }
}
