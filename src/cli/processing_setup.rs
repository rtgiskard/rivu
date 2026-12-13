use super::args::{ProcessingSetup, SetupModel};
use anyhow::{Context, Result, bail, ensure};
use rivu_protocol::model::{Command, NeuralActivation, NeuralRuntime};
use rivu_protocol::{response::AckStatus, wire::CommandReply};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command as Process, Stdio},
};

impl SetupModel {
    fn name(self) -> &'static str {
        match self {
            Self::Gtcrn => "gtcrn",
            Self::UlUnas => "ul-unas",
            Self::Moss => "moss",
            Self::Separate => "separate",
            Self::Df3 => "df3",
        }
    }

    fn native(self) -> bool {
        matches!(self, Self::Gtcrn | Self::UlUnas)
    }
}

#[derive(Deserialize)]
struct Prepared {
    model_manifest: PathBuf,
    worker: Option<PathBuf>,
    interpreter: Option<PathBuf>,
    environment_directory: Option<PathBuf>,
    installed_lock: Option<PathBuf>,
}

#[derive(Serialize)]
struct SetupResult {
    model: &'static str,
    directory: PathBuf,
    environment_directory: Option<PathBuf>,
    installed_lock: Option<PathBuf>,
    model_manifest: PathBuf,
    worker: Option<PathBuf>,
    interpreter: Option<PathBuf>,
    activation_status: Option<AckStatus>,
}

// Installed resources win. Development fallback is tied to this executable's
// checkout build tree, not the caller's working directory.
fn resources() -> Result<PathBuf> {
    let executable = std::env::current_exe().context("Locating the Rivu executable")?;
    if let Some(prefix) = executable.parent().and_then(Path::parent) {
        let installed = prefix.join("share/rivu/audio_processing");
        if installed.join("prepare.py").is_file() {
            return Ok(installed);
        }
    }
    if let Some(directory) = executable.parent() {
        let source = directory.join(env!("RIVU_DEVELOPMENT_RESOURCES"));
        if source.join("prepare.py").is_file() {
            return Ok(source);
        }
    }
    bail!(
        "Audio setup resources are missing; install PREFIX/share/rivu/audio_processing beside the Rivu installation"
    )
}

fn script_result<T: serde::de::DeserializeOwned>(command: &mut Process, stage: &str) -> Result<T> {
    let output = command
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("Starting {stage}"))?;
    if !output.status.success() {
        // Scripts reserve stdout for their result; preserve unexpected diagnostics
        // on failure without contaminating the CLI's machine-readable stdout.
        use std::io::Write;
        std::io::stderr().write_all(&output.stdout)?;
        bail!("{stage} failed ({})", output.status);
    }
    serde_json::from_slice(&output.stdout).with_context(|| format!("Reading {stage} JSON result"))
}

fn activate(data_dir: &Path, model: SetupModel, prepared: &Prepared) -> Result<CommandReply> {
    let python_runtime = || -> Result<NeuralRuntime> {
        Ok(NeuralRuntime {
            worker: prepared
                .worker
                .clone()
                .context("Prepared Python bundle omitted worker")?,
            interpreter: prepared
                .interpreter
                .clone()
                .context("Prepared Python bundle omitted interpreter")?,
        })
    };
    let manifest = prepared.model_manifest.clone();
    let activation = if matches!(model, SetupModel::Separate) {
        NeuralActivation::Separation {
            manifest,
            runtime: python_runtime()?,
        }
    } else {
        NeuralActivation::Speech {
            manifest,
            runtime: (!model.native()).then(python_runtime).transpose()?,
        }
    };
    rivu_client::request_command(
        data_dir,
        Command::NeuralActivate {
            activation: Box::new(activation),
        },
    )
}

fn activation_status(reply: &Result<CommandReply>) -> AckStatus {
    match reply {
        Ok(reply) => reply.status(),
        // Local bundle validation can fail before the client is called.
        Err(error) => error
            .downcast_ref::<rivu_client::CommandFailure>()
            .map_or(AckStatus::NotAdmitted, |failure| failure.status),
    }
}

pub(super) fn run(data_dir: &Path, setup: ProcessingSetup, json: bool) -> Result<()> {
    let data_dir = super::client_path(data_dir.to_path_buf())?;
    let directory = super::client_path(
        setup
            .directory
            .unwrap_or_else(|| data_dir.join("neural").join(setup.model.name())),
    )?;
    // symlink_metadata also refuses dangling symlinks before any installation or download.
    match fs::symlink_metadata(&directory) {
        Ok(_) => bail!(
            "Bundle directory already exists (setup never overwrites): {}",
            directory.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Inspecting bundle destination"),
    }
    let weights = setup.weights.map(super::client_path).transpose()?;
    if let Some(weights) = &weights {
        ensure!(
            weights.is_file(),
            "Weights file does not exist: {}",
            weights.display()
        );
    }
    let interpreter = setup.interpreter.map(super::client_path).transpose()?;
    if let Some(interpreter) = &interpreter {
        ensure!(
            interpreter.is_file(),
            "Interpreter does not exist: {}",
            interpreter.display()
        );
    }
    let scripts = resources()?;
    fs::create_dir_all(
        directory
            .parent()
            .context("Bundle directory needs a parent")?,
    )
    .context("Creating bundle parent directory")?;
    let mut command = Process::new("python3");
    command
        .arg(scripts.join("prepare.py"))
        .arg(if matches!(setup.model, SetupModel::UlUnas) {
            "ul_unas"
        } else {
            setup.model.name()
        })
        .arg("--directory")
        .arg(&directory);
    if let Some(weights) = weights {
        command.arg("--weights").arg(weights);
    } else {
        ensure!(
            setup.download,
            "Choose exactly one of --download or --weights"
        );
        command.arg("--download");
    }
    if !setup.model.native() {
        if let Some(interpreter) = interpreter {
            command.arg("--interpreter").arg(interpreter);
        } else {
            let mut environment = directory.as_os_str().to_os_string();
            environment.push(".environment");
            command
                .arg("--environment-directory")
                .arg(environment)
                .arg("--temporary-directory")
                .arg(data_dir.join(".cache/neural"));
        }
    }
    let prepared: Prepared = script_result(&mut command, "model preparation")?;
    let activation = setup
        .activate
        .then(|| activate(&data_dir, setup.model, &prepared));
    write_result(
        std::io::stdout().lock(),
        json,
        setup.model,
        directory,
        prepared,
        activation,
    )
}

fn write_result(
    mut output: impl Write,
    json: bool,
    model: SetupModel,
    directory: PathBuf,
    prepared: Prepared,
    activation: Option<Result<CommandReply>>,
) -> Result<()> {
    let result = SetupResult {
        model: model.name(),
        directory,
        environment_directory: prepared.environment_directory,
        installed_lock: prepared.installed_lock,
        model_manifest: prepared.model_manifest,
        worker: prepared.worker,
        interpreter: prepared.interpreter,
        activation_status: activation.as_ref().map(activation_status),
    };
    if json {
        serde_json::to_writer(&mut output, &result)?;
    } else {
        serde_json::to_writer_pretty(&mut output, &result)?;
    }
    writeln!(output)?;
    output.flush()?;
    let Some(activation) = activation else {
        return Ok(());
    };
    let error = match activation {
        Ok(reply) => match reply.error() {
            Some(reason) => anyhow::anyhow!("{reason}"),
            None => return Ok(()),
        },
        Err(error) => error,
    };
    let reason = match result.activation_status {
        Some(AckStatus::Unknown) => {
            "Activation outcome unknown. Check current settings before retrying"
        }
        Some(AckStatus::NotAdmitted) => "Activation was not admitted",
        _ => "Activation failed",
    };
    Err(error.context(format!(
        "{reason}. Bundle retained at {} (manifest {})",
        result.directory.display(),
        result.model_manifest.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_retains_prepared_paths_and_distinguishes_uncertain_activation() {
        use rivu_protocol::wire::{CommandOutcome, CommandOutput, CommandReceipt};
        let receipt = |outcome| {
            Ok(CommandReply::Receipt(CommandReceipt {
                revision: 3,
                outcome,
            }))
        };
        for (activation, status) in [
            (None, None),
            (
                Some(receipt(CommandOutcome::Succeeded(CommandOutput::None))),
                Some("Succeeded"),
            ),
            (
                Some(receipt(CommandOutcome::Failed {
                    error: "invalid model".into(),
                    source_tags: None,
                })),
                Some("Failed"),
            ),
            (
                Some(receipt(CommandOutcome::NotAdmitted("busy".into()))),
                Some("NotAdmitted"),
            ),
            (
                Some(receipt(CommandOutcome::Unknown("timeout".into()))),
                Some("Unknown"),
            ),
            (
                Some(Err(rivu_client::CommandFailure {
                    status: AckStatus::Unknown,
                }
                .into())),
                Some("Unknown"),
            ),
        ] {
            let mut output = Vec::new();
            let result = write_result(
                &mut output,
                true,
                SetupModel::Gtcrn,
                "bundle".into(),
                Prepared {
                    model_manifest: "bundle/manifest.json".into(),
                    worker: None,
                    interpreter: None,
                    environment_directory: None,
                    installed_lock: None,
                },
                activation,
            );
            let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
            assert_eq!(value["model_manifest"], "bundle/manifest.json");
            assert_eq!(value["activation_status"], serde_json::json!(status));
            assert_eq!(result.is_ok(), matches!(status, None | Some("Succeeded")));
            if status == Some("Unknown") {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("Check current settings")
                );
            }
        }
    }

    #[test]
    fn existing_bundle_and_dangling_link_are_rejected_before_side_effects() {
        let cache = Path::new(env!("CARGO_MANIFEST_DIR")).join(".cache");
        fs::create_dir_all(&cache).unwrap();
        let root = tempfile::tempdir_in(cache).unwrap();
        let bundle = root.path().join("bundle");
        fs::create_dir(&bundle).unwrap();
        fs::write(bundle.join("manifest.json"), b"existing model").unwrap();
        let missing = root.path().join("missing");
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&missing, &link).unwrap();
        let data = root.path().join("data");
        for directory in [&bundle, &link] {
            let error = run(
                &data,
                ProcessingSetup {
                    model: SetupModel::Moss,
                    download: true,
                    weights: None,
                    directory: Some(directory.clone()),
                    interpreter: None,
                    activate: true,
                },
                true,
            )
            .unwrap_err();
            assert!(error.to_string().contains("already exists"));
            assert!(!data.exists());
            let mut environment = directory.as_os_str().to_os_string();
            environment.push(".environment");
            assert!(!Path::new(&environment).exists());
        }
        assert_eq!(
            fs::read(bundle.join("manifest.json")).unwrap(),
            b"existing model"
        );
        assert_eq!(fs::read_link(link).unwrap(), missing);
        assert!(!missing.exists());
    }
}
