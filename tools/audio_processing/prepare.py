#!/usr/bin/env python3
"""Explicit environment, model preparation and offline bundle provisioning.

  python3 prepare.py moss --download --directory /abs/bundle
  python3 prepare.py separate --weights /abs/model.safetensors --directory /abs/bundle --interpreter /abs/.venv/bin/python
  python3 prepare.py --manifest /abs/old/manifest.json --directory /abs/new

Python models install an isolated CPU environment with uv unless --interpreter
selects an existing environment. Native ONNX models never install Python packages.
Offline reprovisioning reuses the original bundle interpreter by default, keeping
its venv symlink identity. Only explicit preparation downloads; local --weights
still fetches factual publisher provenance and architecture snapshots. --hf-host
selects the pinned Kim mirror; --proxy selects curl without transport fallback.
New bundles are CWD-independent, hash every source/notice and record installed
dependency identities. Unknown weight-license terms are not redistribution grants.
Preparation never overwrites bundles. Failed model preparation removes its new
bundle but retains the dependency environment for reuse.
"""
import argparse
from functools import partial
import importlib.metadata
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

sys.dont_write_bytecode = True
if __package__:
    from . import models
    from .common import check_packages, digest, read_json, require, runtime_files, validate_model_metadata, write_bundle_manifest
else:
    import models
    from common import check_packages, digest, read_json, require, runtime_files, validate_model_metadata, write_bundle_manifest

ENVIRONMENTS = {
    "default": ("3.12", ["torch>=2.13", "torchaudio>=2.11"], [
        "unblend>=1.0", "numpy>=2", "scipy>=1.15", "soundfile>=0.13",
        "einops>=0.8", "rotary-embedding-torch>=0.8", "torchinfo>=1.8", "pystoi>=0.4"]),
    "df3": ("3.11", ["torch==2.1.2+cpu", "torchaudio==2.1.2+cpu"], [
        "deepfilternet==0.5.6", "deepfilterlib==0.5.6", "numpy==1.26.4",
        "scipy==1.11.4", "soundfile==0.12.1", "packaging==23.2",
        "appdirs==1.4.4", "loguru==0.7.3", "requests==2.32.5", "sympy==1.13.3"]),
}
def populate(base, manifest):
    runtime=base/"runtime"
    runtime.mkdir()
    source=Path(__file__).resolve().parent / "runtime"
    for name in runtime_files(manifest["id"]):
        shutil.copyfile(source / name, runtime / name)
    shutil.copyfile(Path(__file__).with_name("common.py"), base / "common.py")
    manifest["runtime"]={"worker":str((runtime/"worker.py").resolve()),"interpreter":os.path.abspath(sys.executable),
                         "model_manifest":str((base/"manifest.json").resolve())}
    write_bundle_manifest(base / "manifest.json", manifest)
    return {"worker":manifest["runtime"]["worker"],"interpreter":manifest["runtime"]["interpreter"],
            "model_manifest":manifest["runtime"]["model_manifest"],"model":manifest["id"]}


def install_environment(model, directory, temporary):
    """Install isolated CPU dependencies; retain environments for reuse on failure."""
    directory.mkdir(parents=True, exist_ok=True)
    if shutil.disk_usage(directory).free < 10 * 1024**3:
        raise ValueError("reserve at least 10 GiB free before installing CPU environments")
    uv = shutil.which("uv")
    if not uv:
        raise ValueError("uv is required; install uv explicitly before preparation")
    temporary.mkdir(parents=True, exist_ok=True)
    env = {**os.environ, "TMPDIR": str(temporary)}
    operation = "df3" if model == "df3" else "default"
    version, torch_requirements, requirements = ENVIRONMENTS[operation]
    target = directory / ("df3-venv" if operation == "df3" else ".venv")
    if not target.exists():
        subprocess.run([uv, "venv", "--managed-python", "--python", version, str(target)],
                       env=env, stdout=sys.stderr, check=True)
    python = str(target / "bin/python")
    subprocess.run([uv, "pip", "install", "--python", python, "--index-url",
                    "https://download.pytorch.org/whl/cpu", *torch_requirements],
                   env=env, stdout=sys.stderr, check=True)
    subprocess.run([uv, "pip", "install", "--python", python, *requirements],
                   env=env, stdout=sys.stderr, check=True)
    subprocess.run([uv, "pip", "check", "--python", python], env=env, stdout=sys.stderr, check=True)
    frozen = subprocess.check_output([uv, "pip", "freeze", "--python", python], env=env, text=True)
    lock = directory / ("df3-installed.txt" if operation == "df3" else "installed.txt")
    lock.write_text(frozen)
    return Path(python), lock


def model_assets(base, manifest):
    model_id = manifest["id"]
    if manifest.get("backend") == "onnx":
        return [Path(manifest["model"])]
    if model_id == "MossFormer2_SE_48K":
        return [Path("model.pt"), Path("LICENSE-APACHE-2.0"),
                *(Path("architecture") / name for name in models.SOURCE_FILES)]
    if model_id == "melband_roformer_kim":
        return [Path("model.safetensors")]
    return models.df3_model_assets(base)


def reprovision(original, target, manifest):
    """Copy local artifacts without downloading or changing the source."""
    old = original.parent
    target.mkdir(mode=0o700)
    try:
        target_device = target.stat().st_dev
        for relative in model_assets(old, manifest):
            require(not relative.is_absolute() and ".." not in relative.parts,
                    "model_manifest", "model asset must be bundle-relative")
            origin = (old / relative).resolve()
            require(origin.is_relative_to(old) and origin.is_file(),
                    "model_missing", "missing/nonlocal model artifact: " + str(relative))
            destination = target / relative
            destination.parent.mkdir(parents=True, exist_ok=True)
            if origin.stat().st_dev == target_device:
                os.link(origin, destination)
            else:
                shutil.copyfile(origin, destination)
        if manifest["id"] == "melband_roformer_kim":
            models.write_kim_registry(target)
        if manifest.get("backend") == "onnx":
            write_bundle_manifest(target / "manifest.json", manifest)
            return {"model_manifest": str(target / "manifest.json"), "backend": "onnx"}
        return populate(target, manifest)
    except BaseException:
        shutil.rmtree(target)
        raise


def provision(args, parser):
    original = args.manifest.resolve()
    raw = read_json(original)
    target = args.directory.resolve()
    native = raw.get("backend") == "onnx"
    if not native and not args.populate_new and not args.provision_in_process:
        interpreter = args.interpreter or Path(raw.get("runtime", {}).get("interpreter", sys.executable))
        if not interpreter.is_absolute() or not interpreter.is_file():
            parser.error("provisioning requires an existing absolute Python interpreter")
        if os.path.abspath(sys.executable) != str(interpreter):
            return json.loads(subprocess.check_output([
                str(interpreter), str(Path(__file__).resolve()), "--manifest", str(original),
                "--directory", str(target), "--provision-in-process"], text=True))
    if args.populate_new and isinstance(raw.get("packages"), list):
        raw["packages"] = {name: importlib.metadata.version(name) for name in raw["packages"]}
    validate_model_metadata(raw, raw["operation"])
    manifest = {key: raw[key] for key in (
        "version", "operation", "id", "backend", "model", "provenance", "geometry", "packages",
    ) if key in raw}
    if not native:
        check_packages(manifest)
    if args.populate_new:
        if native or target != original.parent or (target / "runtime").exists():
            parser.error("internal populate requires newly prepared Python directory without runtime")
        # The parent owns this directory and rolls it back if population fails.
        return populate(target, manifest)
    if target.exists() or not target.parent.is_dir():
        parser.error("directory must not exist and parent must already exist")
    return reprovision(original, target, manifest)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("model", nargs="?", choices=("moss", "separate", "df3", "ul_unas", "gtcrn"))
    parser.add_argument("--directory", type=Path, required=True)
    parser.add_argument("--manifest", type=Path, help="offline reprovisioning from local model assets")
    parser.add_argument("--interpreter", type=Path, help="existing absolute Python executable; preserve its venv symlink")
    parser.add_argument("--environment-directory", type=Path, help="isolated dependency root; default: BUNDLE.environment")
    parser.add_argument("--temporary-directory", type=Path, help="dependency extraction/build cache; default: BUNDLE_PARENT/.cache/neural")
    parser.add_argument("--download", action="store_true")
    parser.add_argument("--weights", type=Path)
    parser.add_argument("--hf-host", choices=("huggingface.co", "hf-mirror.com"), default="huggingface.co")
    parser.add_argument("--proxy", help="explicit preparation-only curl proxy; no direct transport fallback")
    parser.add_argument("--populate-new", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--provision-in-process", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.manifest:
        if args.model or args.download or args.weights or args.environment_directory:
            parser.error("--manifest is offline reprovisioning, not model installation/preparation")
        result = provision(args, parser)
        print(json.dumps({"environment_directory": None, "installed_lock": None, **result}))
        return
    if not args.model or args.populate_new or args.provision_in_process:
        parser.error("choose a model or --manifest")
    if args.download == bool(args.weights):
        parser.error("choose exactly one of --download or --weights")
    target = args.directory.resolve()
    if target.exists() or not target.parent.is_dir():
        parser.error("directory must not exist and parent must already exist")
    if shutil.disk_usage(target.parent).free < 2 * 1024**3:
        parser.error("reserve 2 GiB free before preparing models")
    native = args.model in ("ul_unas", "gtcrn")
    if not native and args.interpreter and (not args.interpreter.is_absolute() or not args.interpreter.is_file()):
        parser.error("--interpreter must name an existing absolute Python executable")
    environment = lock = None
    target.mkdir(mode=0o700)
    try:
        if not native and args.interpreter is None:
            environment = Path(os.path.abspath(args.environment_directory or target.with_name(target.name + ".environment")))
            if environment == target or environment.is_relative_to(target):
                raise ValueError("environment directory must be outside the immutable model bundle")
            temporary = args.temporary_directory or target.parent / ".cache/neural"
            args.interpreter, lock = install_environment(args.model, environment, Path(os.path.abspath(temporary)))
        fetch = partial(models.download, proxy=args.proxy)
        manifest, pinned_hashes = models.prepare_model(args, target, fetch)
        for name, expected in pinned_hashes.items():
            require(digest(target / name) == expected, "model_hash",
                    "Bundle file differs from pinned publisher artifact: " + name)
        if native:
            write_bundle_manifest(target / "manifest.json", manifest)
            result = {"model_manifest": str(target / "manifest.json"), "backend": "onnx"}
        else:
            (target / "manifest.json").write_text(json.dumps(manifest))
            result = json.loads(subprocess.check_output([
                str(args.interpreter), str(Path(__file__).resolve()), "--manifest", str(target / "manifest.json"),
                "--directory", str(target), "--populate-new"], text=True))
        print(json.dumps({**result, "environment_directory": str(environment) if environment else None,
                          "installed_lock": str(lock) if lock else None}))
    except BaseException:
        if target.exists():
            shutil.rmtree(target)
        raise


if __name__ == "__main__":
    main()
