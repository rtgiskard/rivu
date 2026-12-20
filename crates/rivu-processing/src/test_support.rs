use super::*;
use std::path::{Path, PathBuf};

pub(super) fn samples(pcm: &audio::PcmAudio) -> Vec<f32> {
    let mut samples = vec![0.0; pcm.frames() as usize * usize::from(pcm.channels())];
    assert_eq!(pcm.read_frames(0, &mut samples), pcm.frames() as usize);
    samples
}

pub(super) const CHAIN_OUTPUT: GraphPort = GraphPort { node: 2, port: 0 };

pub(super) fn graph_request(mode: GraphExecutionMode) -> GraphRequest {
    GraphRequest {
        target: Some(CHAIN_OUTPUT),
        mode,
        source_run: None,
        cached_output: None,
        audio_export: None,
    }
}

pub(super) fn unity_mix() -> GraphNodeKind {
    GraphNodeKind::Mix {
        gains_db: vec![0.0; 2],
        muted: vec![false; 2],
        solo: vec![false; 2],
    }
}

pub(super) fn unity_fir(taps: usize) -> GraphNodeKind {
    GraphNodeKind::Equalizer {
        config: rivu_dsp::equalizer::config::EqualizerConfig {
            enabled: true,
            ..Default::default()
        },
        implementation: EqImplementation::LinearPhase { taps },
    }
}

pub(super) fn bypassed_iir() -> GraphNodeKind {
    GraphNodeKind::Equalizer {
        config: Default::default(),
        implementation: EqImplementation::Iir,
    }
}

pub(super) fn chain(kinds: Vec<GraphNodeKind>) -> ProcessingGraph {
    let mut graph = ProcessingGraph::default();
    graph.edges.clear();
    let mut from = GraphPort { node: 1, port: 0 };
    for (index, kind) in kinds.into_iter().enumerate() {
        let id = index as u64 + 3;
        graph.nodes.push(GraphNode {
            id,
            kind,
            position: [0.0; 2],
        });
        let to = GraphPort { node: id, port: 0 };
        graph.edges.push(GraphEdge { from, to });
        from = to;
        graph.next_id = id + 1;
    }
    graph.edges.push(GraphEdge {
        from,
        to: CHAIN_OUTPUT,
    });
    graph
}

/// Build the provisioned worker/runtime sidecars used by real neural subprocess tests.
pub(super) fn real_dry_speech_bundle(
    directory: &Path,
) -> (rivu_format::config::NeuralConfig, String) {
    let setup = std::process::Command::new("python3")
        .arg("-B")
        .arg(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../tools/audio_processing/bundle_fixture.py"),
        )
        .arg(directory)
        .output()
        .expect("dry worker fixture requires python3 on PATH");
    assert!(
        setup.status.success(),
        "{}",
        String::from_utf8_lossy(&setup.stderr)
    );
    let stdout = String::from_utf8(setup.stdout).unwrap();
    let (hash, interpreter) = stdout.trim_end().split_once('\n').unwrap();
    let config = rivu_format::config::NeuralConfig {
        speech_interpreter: interpreter.into(),
        worker: directory.join("runtime/worker.py"),
        speech_manifest: Some(directory.join("manifest.json")),
        speech_wet_mix: 0.0,
        ..Default::default()
    };
    (config, hash.to_owned())
}
