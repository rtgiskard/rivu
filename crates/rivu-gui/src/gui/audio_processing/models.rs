use rivu_format::config::NeuralConfig;
use rivu_protocol::model::{NeuralRuntime, ProcessingOperation};
use serde_json::Value;
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const MAX_CANDIDATES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ModelBackend {
    Native,
    Python,
}

#[derive(Clone, Debug)]
pub(super) struct ModelCandidate {
    pub(super) operation: ProcessingOperation,
    pub(super) id: String,
    pub(super) manifest: PathBuf,
    pub(super) backend: ModelBackend,
    pub(super) runtime: Option<NeuralRuntime>,
    show_directory: bool,
}

impl ModelCandidate {
    pub(super) fn label(&self) -> String {
        let backend = match self.backend {
            ModelBackend::Native => "ONNX",
            ModelBackend::Python => "Python",
        };
        if self.show_directory
            && let Some(directory) = self.manifest.parent().and_then(Path::file_name)
        {
            return format!(
                "{} · {} · {}",
                self.id,
                backend,
                directory.to_string_lossy()
            );
        }
        format!("{} · {}", self.id, backend)
    }

    pub(super) fn apply_to(&self, config: &mut NeuralConfig) -> bool {
        match (self.operation, &self.runtime) {
            (ProcessingOperation::Speech, Some(runtime)) => {
                config.speech_manifest = Some(self.manifest.clone());
                config.speech_interpreter = runtime.interpreter.clone();
                config.worker = runtime.worker.clone();
            }
            (ProcessingOperation::Speech, None) => {
                config.speech_manifest = Some(self.manifest.clone());
            }
            (ProcessingOperation::Separate, Some(runtime)) => {
                config.separation_manifest = Some(self.manifest.clone());
                config.separation_interpreter = runtime.interpreter.clone();
                config.worker = runtime.worker.clone();
            }
            (ProcessingOperation::Separate, None) => return false,
            _ => return false,
        }
        true
    }
}

pub(super) fn scan(data_dir: &Path) -> Vec<ModelCandidate> {
    let root = data_dir.join("neural");
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut manifests = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let file_type = entry.file_type().ok()?;
            if !file_type.is_dir() {
                return None;
            }
            let manifest = entry.path().join("manifest.json");
            manifest.is_file().then_some(manifest)
        })
        .collect::<Vec<_>>();
    manifests.sort();

    let mut candidates: Vec<_> = manifests
        .into_iter()
        .take(MAX_CANDIDATES)
        .filter_map(|manifest| read_candidate(&manifest))
        .collect();
    for index in 0..candidates.len() {
        let (seen, remaining) = candidates.split_at_mut(index);
        let (candidate, rest) = remaining.split_first_mut().unwrap();
        candidate.show_directory = seen.iter().chain(rest.iter()).any(|other| {
            candidate.operation == other.operation
                && candidate.id == other.id
                && candidate.backend == other.backend
        });
    }
    candidates
}

fn read_candidate(manifest: &Path) -> Option<ModelCandidate> {
    let mut bytes = Vec::new();
    fs::File::open(manifest)
        .ok()?
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return None;
    }
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let operation = match value.get("operation")?.as_str()? {
        "speech" => ProcessingOperation::Speech,
        "separate" => ProcessingOperation::Separate,
        _ => return None,
    };
    let id = value.get("id")?.as_str()?.to_owned();
    let backend = match value.get("backend").and_then(Value::as_str) {
        Some("onnx") if operation == ProcessingOperation::Speech => ModelBackend::Native,
        None | Some("python") => ModelBackend::Python,
        _ => return None,
    };
    let runtime = if backend == ModelBackend::Python {
        let runtime = value.get("runtime")?;
        Some(NeuralRuntime {
            worker: PathBuf::from(runtime.get("worker")?.as_str()?),
            interpreter: PathBuf::from(runtime.get("interpreter")?.as_str()?),
        })
    } else {
        None
    };
    Some(ModelCandidate {
        operation,
        id,
        manifest: manifest.to_path_buf(),
        backend,
        runtime,
        show_directory: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn write_manifest(root: &Path, name: &str, operation: &str, backend: Option<&str>) {
        let directory = root.join(name);
        fs::create_dir_all(&directory).unwrap();
        let mut value = serde_json::json!({
            "version": 1,
            "operation": operation,
            "id": name,
            "packages": {"fixture": "1"}
        });
        if let Some(backend) = backend {
            value["backend"] = backend.into();
        } else {
            value["runtime"] = serde_json::json!({
                "worker": "/bundle/runtime/worker.py",
                "interpreter": "/bundle/.venv/bin/python",
                "model_manifest": "/bundle/manifest.json"
            });
        }
        fs::write(
            directory.join("manifest.json"),
            serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn scans_only_immediate_neural_bundles_and_keeps_operations() {
        let directory = TempDir::new().unwrap();
        let root = directory.path().join("neural");
        write_manifest(&root, "GTCRN", "speech", Some("onnx"));
        write_manifest(&root, "melband_roformer_kim", "separate", None);
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(
            root.join("nested/manifest.json"),
            br#"{"version":1,"operation":"speech","id":"nested"}"#,
        )
        .unwrap();

        let candidates = scan(directory.path());
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].operation, ProcessingOperation::Speech);
        assert_eq!(candidates[0].backend, ModelBackend::Native);
        assert_eq!(candidates[1].operation, ProcessingOperation::Separate);
        assert!(candidates[1].runtime.is_some());
    }

    #[test]
    fn labels_only_matching_choices_with_their_bundle_directory() {
        let directory = TempDir::new().unwrap();
        let root = directory.path().join("neural");
        for (name, operation) in [("new", "speech"), ("old", "speech"), ("other", "separate")] {
            write_manifest(&root, name, operation, None);
            let manifest = root.join(name).join("manifest.json");
            let mut value: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
            value["id"] = "shared".into();
            fs::write(manifest, serde_json::to_vec(&value).unwrap()).unwrap();
        }
        write_manifest(&root, "unique", "speech", Some("onnx"));

        let labels: Vec<_> = scan(directory.path())
            .iter()
            .map(ModelCandidate::label)
            .collect();
        assert_eq!(
            labels,
            [
                "shared · Python · new",
                "shared · Python · old",
                "shared · Python",
                "unique · ONNX"
            ]
        );
    }

    #[test]
    fn ignores_malformed_and_unknown_manifests() {
        let directory = TempDir::new().unwrap();
        let root = directory.path().join("neural");
        fs::create_dir_all(root.join("bad")).unwrap();
        fs::write(root.join("bad/manifest.json"), b"not json").unwrap();
        fs::create_dir_all(root.join("unknown")).unwrap();
        fs::write(
            root.join("unknown/manifest.json"),
            br#"{"version":1,"operation":"other","id":"unknown"}"#,
        )
        .unwrap();
        fs::create_dir_all(root.join("unsupported")).unwrap();
        fs::write(
            root.join("unsupported/manifest.json"),
            br#"{"version":1,"operation":"speech","id":"unsupported","backend":"future","runtime":{"worker":"/bundle/worker.py","interpreter":"/bundle/python"}}"#,
        )
        .unwrap();
        assert!(scan(directory.path()).is_empty());
    }

    #[test]
    fn applies_python_bundle_runtime_atomically_to_the_matching_operation() {
        let candidate = ModelCandidate {
            operation: ProcessingOperation::Speech,
            id: "speech".into(),
            manifest: "/bundle/manifest.json".into(),
            backend: ModelBackend::Python,
            runtime: Some(NeuralRuntime {
                worker: "/bundle/runtime/worker.py".into(),
                interpreter: "/bundle/.venv/bin/python".into(),
            }),
            show_directory: false,
        };
        let mut config = NeuralConfig::default();
        assert!(candidate.apply_to(&mut config));
        assert_eq!(config.speech_manifest, Some("/bundle/manifest.json".into()));
        assert_eq!(
            config.speech_interpreter,
            std::path::PathBuf::from("/bundle/.venv/bin/python")
        );
        assert_eq!(
            config.worker,
            std::path::PathBuf::from("/bundle/runtime/worker.py")
        );
        assert_eq!(config.separation_manifest, None);
    }
}
