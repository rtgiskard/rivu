"""Behavioral checks; optional real-model tests use explicitly prepared manifests.

Set RIVU_SPEECH_MANIFEST and/or RIVU_KIM_MANIFEST.
Run with the corresponding prepared interpreter: python -m unittest discover -s tools/audio_processing -p 'test_*.py'
"""
import importlib.util
import json
import os
from pathlib import Path
import tempfile
from unittest.mock import patch
import unittest
from runtime.worker import VERSION, deny_network, resample_exact, validate_request
from bundle_fixture import bundle_fixture
from common import MAX_REPORT_BYTES, WorkerError, canonical_digest, digest, validate_manifest
from export import process_export

ROOT = Path(__file__).resolve().parents[2]

def export_request():
    return {"version":1,"task_id":"test","operation":"speech","input_path":"/input.wav",
            "output_dir":"/new-output","model_manifest":"/manifest.json"}

class ProducerIdentityTests(unittest.TestCase):
    def make_sources(self, root, rate=8000):
        import numpy as np
        import soundfile as sf
        source, replacement = root / "source.wav", root / "replacement.wav"
        original = np.array([[0.25], [-0.25]], dtype="float32")
        sf.write(source, original, rate, subtype="FLOAT")
        sf.write(replacement, original * 3, rate, subtype="FLOAT")
        self.assertEqual(source.stat().st_size, replacement.stat().st_size)
        return source, replacement, original

    def test_file_windows_reread_overlap_and_return_only_available_frames(self):
        from contextlib import ExitStack
        import numpy as np
        import soundfile as sf
        from export import FileInput
        with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
            path = Path(directory) / "source.wav"
            audio = np.arange(24, dtype="float32").reshape(12, 2)
            sf.write(path, audio, 8000, subtype="FLOAT")
            source = FileInput(path, stack)
            first = source.window(0, 4)
            np.testing.assert_array_equal(first, audio[:4])
            first[:] = -1
            larger = source.window(2, 8)
            np.testing.assert_array_equal(larger, audio[2:8])
            tail = source.window(9, 14)
            np.testing.assert_array_equal(tail, audio[9:])
            self.assertTrue(np.shares_memory(larger, tail))

    def test_export_rejects_replacement_and_in_place_changes(self):
        import numpy as np
        import soundfile as sf
        for replace in (True, False):
            with self.subTest(replace=replace), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                source, replacement, original = self.make_sources(root)
                output = root / "export"
                request = {**export_request(), "input_path":str(source), "output_dir":str(output)}
                def process(control, admitted, write, emit, *, streaming):
                    self.assertFalse(streaming)
                    if replace:
                        replacement.replace(source)
                        np.testing.assert_array_equal(admitted.window(0, 2), original)
                    else:
                        sf.write(source, original * 3, 8000, subtype="FLOAT")
                    admitted.finish()
                    self.fail("changed source was accepted")
                with patch("export.worker._process_validated", side_effect=process):
                    with self.assertRaises(WorkerError) as error:
                        process_export(request, lambda *args, **kwargs: None)
                self.assertEqual(error.exception.code, "source_changed")
                self.assertFalse(output.exists())

    def test_export_rejects_replacement_during_admission(self):
        import soundfile as sf
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source, replacement, _ = self.make_sources(root)
            open_audio = sf.SoundFile
            def replace_after_open(*args, **kwargs):
                reader = open_audio(*args, **kwargs)
                replacement.replace(source)
                return reader
            request = {**export_request(), "input_path":str(source), "output_dir":str(root / "export")}
            with patch("soundfile.SoundFile", side_effect=replace_after_open):
                with self.assertRaises(WorkerError) as error:
                    process_export(request, lambda *args, **kwargs: None)
            self.assertEqual(error.exception.code, "source_changed")

    def test_reference_rejects_replacement_while_loading(self):
        import reference
        from export import FileInput
        with tempfile.TemporaryDirectory() as directory:
            source, replacement, _ = self.make_sources(Path(directory))
            read = FileInput.window
            def replace_after_read(admitted, left, right):
                audio = read(admitted, left, right)
                replacement.replace(source)
                return audio
            with patch.object(FileInput, "window", replace_after_read):
                with self.assertRaises(WorkerError) as error:
                    reference.load_source(source)
            self.assertEqual(error.exception.code, "source_changed")

    def test_reference_retains_captured_identity_after_loading(self):
        import numpy as np
        import reference
        with tempfile.TemporaryDirectory() as directory:
            source, replacement, original = self.make_sources(Path(directory))
            expected_digest = digest(source)
            audio, rate, captured_digest = reference.load_source(source)
            replacement.replace(source)
            np.testing.assert_array_equal(audio, original)
            self.assertEqual(rate, 8000)
            self.assertEqual(captured_digest, expected_digest)
            self.assertNotEqual(captured_digest, digest(source))

    def run_reference(self, manifest, source, destination, infer):
        import io
        import sys
        import scipy.signal  # Load before substituting the torch module.
        from contextlib import redirect_stdout
        from types import SimpleNamespace
        import reference
        fake_torch = SimpleNamespace(set_num_threads=lambda value: None,
            set_num_interop_threads=lambda value: None, manual_seed=lambda value: None,
            backends=SimpleNamespace(cuda=SimpleNamespace(matmul=SimpleNamespace()), cudnn=SimpleNamespace()))
        stdout = io.StringIO()
        argv = ["reference.py", "--model-manifest", str(manifest), "--input", str(source),
                "--output", str(destination)]
        with patch.object(sys, "argv", argv), patch.dict(sys.modules, {"torch":fake_torch}), \
             patch.object(reference, "check_packages"), patch.object(reference, "deny_network"), \
             patch.object(reference, "moss_reference_sources", return_value={}), \
             patch.object(reference, "upstream_moss", side_effect=infer), redirect_stdout(stdout):
            reference.main()
        return json.loads(stdout.getvalue())

    def test_reference_completion_does_not_hash_replacement_after_inference(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source, replacement, _ = self.make_sources(root, rate=48000)
            expected_digest = digest(source)
            manifest = root / "manifest.json"
            bundle_fixture(root)
            expected_manifest_digest = digest(manifest)
            def infer(base, audio, device, sources):
                replacement.replace(source)
                manifest.write_text('{"operation":"separate"}')
                return audio
            report = self.run_reference(manifest, source, root / "reference.wav", infer)
            self.assertEqual(report["source_sha256"], expected_digest)
            self.assertNotEqual(report["source_sha256"], digest(source))
            self.assertEqual(report["manifest_sha256"], expected_manifest_digest)
            self.assertNotEqual(report["manifest_sha256"], digest(manifest))
            self.assertEqual(report["frames"], 2)

    def test_reference_preserves_destination_created_during_inference(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source, _, _ = self.make_sources(root, rate=48000)
            manifest = root / "manifest.json"
            bundle_fixture(root)
            destination = root / "reference.wav"
            sentinel = b"created by another operation during inference"
            def infer(base, audio, device, sources):
                destination.write_bytes(sentinel)
                return audio
            with self.assertRaises(FileExistsError):
                self.run_reference(manifest, source, destination, infer)
            self.assertEqual(destination.read_bytes(), sentinel)

class ProvisionTests(unittest.TestCase):
    def test_initial_construction_then_reprovision_preserves_source(self):
        import io
        import sys
        from contextlib import redirect_stdout
        import prepare

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "prepared"
            source.mkdir()
            checkpoint = source / "model.pt"
            checkpoint.write_bytes(b"fixture checkpoint")
            (source / "LICENSE-APACHE-2.0").write_text("fixture notice")
            (source / "architecture").mkdir()
            for name in prepare.models.SOURCE_FILES:
                (source / "architecture" / name).write_text("# fixture architecture\n")
            (source / "reference_decode.py").write_text("# reference only\n")
            (source / "weight-license.txt").write_text("old weight notice")
            manifest_path = source / "manifest.json"
            manifest_path.write_text(json.dumps({"version":1, "operation":"speech", "id":"MossFormer2_SE_48K",
                "packages":{"fixture":"1"},
                "provenance":{"license_source":"https://example.invalid/model-license"}}))
            with patch("common.importlib.metadata.version", return_value="1"), redirect_stdout(io.StringIO()):
                construction = manifest_path.read_bytes()
                bundled = root / "bundled"
                with patch.object(sys, "argv", ["prepare.py", "--manifest", str(manifest_path),
                                               "--directory", str(bundled)]):
                    prepare.main()
                self.assertEqual(validate_manifest(bundled / "manifest.json", "speech")["id"], "MossFormer2_SE_48K")
                self.assertEqual(manifest_path.read_bytes(), construction)
                with patch.object(sys, "argv", ["prepare.py", "--manifest", str(manifest_path),
                                               "--directory", str(source), "--populate-new"]), \
                     patch.object(prepare, "populate", side_effect=OSError("cannot populate bundle")):
                    with self.assertRaisesRegex(OSError, "cannot populate bundle"):
                        prepare.main()
                self.assertEqual(manifest_path.read_bytes(), construction)
                unbound = json.loads(construction)
                unbound["packages"] = ["fixture"]
                manifest_path.write_text(json.dumps(unbound))
                with patch.object(sys, "argv", ["prepare.py", "--manifest", str(manifest_path),
                                               "--directory", str(source), "--populate-new"]):
                    prepare.main()
                self.assertEqual(validate_manifest(manifest_path, "speech")["id"], "MossFormer2_SE_48K")
                self.assertEqual(json.loads(manifest_path.read_text())["packages"], {"fixture":"1"})
                before = manifest_path.read_bytes()
                target = root / "reprovisioned"
                with patch.object(sys, "argv", ["prepare.py", "--manifest", str(manifest_path),
                                               "--directory", str(target)]):
                    prepare.main()
            current = validate_manifest(target / "manifest.json", "speech")
            self.assertEqual(current["runtime"]["worker"], str(target / "runtime/worker.py"))
            self.assertEqual(manifest_path.read_bytes(), before)
            self.assertEqual((target / "model.pt").read_bytes(), checkpoint.read_bytes())
            self.assertEqual(current["provenance"]["license_source"], "https://example.invalid/model-license")
            self.assertFalse((target / "weight-license.txt").exists())
            self.assertFalse((target / "reference_decode.py").exists())
            self.assertTrue((target / "LICENSE-APACHE-2.0").is_file())
            self.assertFalse((target / "resources/licenses").exists())
            self.assertEqual({path.name for path in (target / "runtime").iterdir()}, {"worker.py", "mossformer.py"})

class PreparationTests(unittest.TestCase):
    def test_native_preparation_binds_pins_without_installing_environment(self):
        import io
        import sys
        from contextlib import redirect_stdout
        from types import SimpleNamespace
        import prepare
        from hashlib import sha256
        graph = b"fixture graph"
        checksum = sha256(graph).hexdigest()
        for model, model_id, artifact_name in (
            ("gtcrn", "GTCRN", "GTCRN_ARTIFACT"),
            ("ul_unas", "UL_UNAS", "ULUNAS_ARTIFACT"),
        ):
            upstream_path, _, _ = getattr(prepare.models, artifact_name)
            artifact = (upstream_path, len(graph), checksum)
            for corrupt in (False, True):
                with self.subTest(model=model, corrupt=corrupt), tempfile.TemporaryDirectory() as directory:
                    target = Path(directory) / "bundle"
                    def download(_url, path, _maximum, *, proxy):
                        path.write_bytes(b"!" + graph[1:] if corrupt else graph)
                    stdout = io.StringIO()
                    with patch.object(sys, "argv", ["prepare.py", model, "--directory", str(target), "--download"]), \
                         patch.object(prepare.models, artifact_name, artifact), \
                         patch.object(prepare.models, "download", side_effect=download), \
                         patch.object(prepare, "install_environment", side_effect=AssertionError("native environment install")), \
                         patch.object(prepare.subprocess, "check_output", side_effect=AssertionError("native Python subprocess")), \
                         patch.object(prepare.shutil, "disk_usage", return_value=SimpleNamespace(free=16 * 1024**3)), redirect_stdout(stdout):
                        if corrupt:
                            with self.assertRaises(WorkerError) as failure:
                                prepare.main()
                            self.assertEqual(failure.exception.code, "model_hash")
                            self.assertFalse(target.exists())
                            self.assertEqual(stdout.getvalue(), "")
                            continue
                        prepare.main()
                    result = json.loads(stdout.getvalue())
                    self.assertEqual(result["model_manifest"], str(target / "manifest.json"))
                    self.assertIsNone(result["environment_directory"])
                    self.assertIsNone(result["installed_lock"])
                    self.assertNotIn("interpreter", result)
                    manifest = json.loads((target / "manifest.json").read_text())
                    self.assertEqual(manifest["id"], model_id)
                    self.assertNotIn("files", manifest)
                    self.assertEqual({p.name for p in target.iterdir()}, {"manifest.json", "model.onnx"})
                    provenance = manifest["provenance"]
                    self.assertEqual(provenance["license_source"], provenance["weights"].removesuffix(upstream_path) + "LICENSE")

    def test_df3_bundle_retains_extracted_model_and_preserves_supplied_archive(self):
        from hashlib import sha256
        from shutil import copyfile
        from types import SimpleNamespace
        from zipfile import ZipFile
        import models

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            archive = root / "supplied.zip"
            with ZipFile(archive, "w") as bundle:
                bundle.writestr("DeepFilterNet3/config.ini", "[model]\n")
                bundle.writestr("DeepFilterNet3/checkpoints/model_1.ckpt.best", b"fixture weights")
            archive_bytes = archive.read_bytes()
            checksum = sha256(archive_bytes).hexdigest()
            for download in (False, True):
                with self.subTest(download=download):
                    target = root / str(download)
                    target.mkdir()
                    fetch = unittest.mock.Mock(side_effect=lambda url, path, limit: copyfile(archive, path))
                    with patch.object(models, "WEIGHT_SHA256", checksum), \
                         patch.object(models, "WEIGHT_SIZE", len(archive_bytes)):
                        result = models.prepare_df3(SimpleNamespace(download=download, weights=archive), target, fetch)
                    if download:
                        fetch.assert_called_once_with(models.WEIGHT_URL, target / "upstream-model.zip", len(archive_bytes))
                    else:
                        fetch.assert_not_called()
                    self.assertEqual({path.name for path in target.iterdir()}, {"DeepFilterNet3"})
                    self.assertEqual((target / "DeepFilterNet3/config.ini").read_text(), "[model]\n")
                    self.assertEqual((target / "DeepFilterNet3/checkpoints/model_1.ckpt.best").read_bytes(), b"fixture weights")
                    self.assertEqual(result["provenance"]["weights_sha256"], checksum)
                    self.assertEqual(archive.read_bytes(), archive_bytes)

    def test_df3_setup_rejects_an_archive_without_model_weights(self):
        from types import SimpleNamespace
        from zipfile import ZipFile
        import models

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            archive = root / "supplied.zip"
            with ZipFile(archive, "w") as bundle:
                bundle.writestr("DeepFilterNet3/config.ini", "[model]\n")
                bundle.writestr("DeepFilterNet3/checkpoints/optimizer_1.ckpt", b"optimizer state")
            with self.assertRaisesRegex(WorkerError, "missing DeepFilterNet3 checkpoint"):
                models.prepare_df3(SimpleNamespace(download=False, weights=archive), root / "bundle", None)

    def test_failed_preparation_removes_new_bundle_but_preserves_environment(self):
        import sys
        from types import SimpleNamespace
        import prepare
        for existing in (False, True):
            with self.subTest(existing=existing), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                target, environment = root / "bundle", root / "environment"
                if existing:
                    environment.mkdir()
                    (environment / "sentinel").write_text("user environment")
                def install(*args):
                    environment.mkdir(exist_ok=True)
                    return Path(sys.executable), environment / "installed.txt"
                with patch.object(sys, "argv", ["prepare.py", "moss", "--directory", str(target), "--download",
                                               "--environment-directory", str(environment)]), \
                     patch.object(prepare, "install_environment", side_effect=install), \
                     patch.object(prepare.models, "prepare_model", side_effect=ValueError("artifact failure")), \
                     patch.object(prepare.shutil, "disk_usage", return_value=SimpleNamespace(free=16 * 1024**3)):
                    with self.assertRaisesRegex(ValueError, "artifact failure"):
                        prepare.main()
                self.assertFalse(target.exists())
                self.assertTrue(environment.exists())
                if existing:
                    self.assertEqual((environment / "sentinel").read_text(), "user environment")


class ProtocolTests(unittest.TestCase):
    def request(self):
        return {"version":VERSION,"task_id":"test","operation":"speech","sample_rate":8000,
                "channels":1,"frames":8,"model_manifest":"/manifest.json"}

    def test_duration_uses_source_rate_for_both_operations(self):
        for operation, channels, rate in (("speech", 1, 8000), ("speech", 2, 44100),
                                          ("separate", 2, 48000), ("separate", 2, 192000)):
            with self.subTest(operation=operation, channels=channels, rate=rate):
                limit = 14400 * rate
                request = {**self.request(), "operation":operation, "channels":channels,
                           "sample_rate":rate, "frames":limit}
                self.assertEqual(validate_request(request)["frames"], limit)
                with self.assertRaises(WorkerError) as error:
                    validate_request({**request, "frames":limit + 1})
                self.assertEqual(error.exception.code, "input_duration")

    @unittest.skipUnless(importlib.util.find_spec("jsonschema"), "jsonschema required for request protocol validation")
    def test_schema_separation_requires_stereo_and_speech_preserves_both_layouts(self):
        import jsonschema
        schema = json.loads((Path(__file__).parent / "runtime/request.schema.json").read_text())
        validator = jsonschema.Draft202012Validator(schema)
        for operation in ("speech", "separate"):
            for channels in (1, 2):
                request = {**self.request(), "operation":operation, "channels":channels}
                with self.subTest(operation=operation, channels=channels):
                    if operation == "separate" and channels == 1:
                        self.assertFalse(validator.is_valid(request))
                        with self.assertRaises(WorkerError) as error:
                            validate_request(request)
                        self.assertEqual(error.exception.code, "input_channels")
                    else:
                        validator.validate(request)
                        validate_request(request)

    @unittest.skipUnless(importlib.util.find_spec("jsonschema"), "jsonschema required for request protocol validation")
    def test_schema_outer_bound_does_not_replace_semantic_duration_validation(self):
        import jsonschema
        schema = json.loads((Path(__file__).parent / "runtime/request.schema.json").read_text())
        validator = jsonschema.Draft202012Validator(schema)
        # The schema intentionally cannot multiply sibling fields. A consumer
        # must still run semantic validation even after schema acceptance.
        request = {**self.request(), "sample_rate":8000, "frames":14400 * 8000 + 1}
        validator.validate(request)
        with self.assertRaises(WorkerError) as error:
            validate_request(request)
        self.assertEqual(error.exception.code, "input_duration")
        validator.validate({**request, "sample_rate":192000, "frames":14400 * 192000})
        self.assertFalse(validator.is_valid({**request, "sample_rate":192000, "frames":14400 * 192000 + 1}))

    def test_controls_reject_nonfinite_wrong_operation_and_unknown(self):
        for parameters in ({"wet_mix":float("nan")}, {"wet_mix":1.1}, {"overlap":0.5}, {"wet_mix":True},
                           {"unknown_control":0}, {"post_filter":0}):
            with self.subTest(parameters=parameters), self.assertRaises(WorkerError):
                validate_request({**self.request(),"parameters":parameters})
        for fields in ({"threads":9}, {"model_manifest":"relative.json"}):
            with self.subTest(fields=fields), self.assertRaises(WorkerError):
                validate_request({**self.request(), **fields})

    def test_distinct_models_select_per_manifest_without_license_gate(self):
        scratch = ROOT / ".cache/neural/tests"
        scratch.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=scratch) as directory:
            base = Path(directory)
            for operation, models in (("separate", ("melband_roformer_kim",)),
                                      ("speech", ("MossFormer2_SE_48K", "DeepFilterNet3"))):
                for model in models:
                    with self.subTest(model=model):
                        manifest = bundle_fixture(base, operation, model)
                        path = base / "manifest.json"
                        self.assertEqual(validate_manifest(path,operation)["id"],model)
                        with self.assertRaises(WorkerError):
                            validate_manifest(path,"speech" if operation=="separate" else "separate")
            manifest["id"] = "unknown-engine"
            path.write_text(json.dumps(manifest))
            with self.assertRaisesRegex(WorkerError,"unsupported model") as error:
                validate_manifest(path,operation)
            self.assertEqual(error.exception.code, "model_manifest")

    def test_construction_manifest_cannot_be_admitted_for_inference(self):
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory)
            manifest = bundle_fixture(base)
            manifest.pop("runtime")
            path = base / "manifest.json"
            path.write_text(json.dumps(manifest))
            with self.assertRaisesRegex(WorkerError, "provisioned runtime"):
                validate_manifest(path, "speech")

    def test_runtime_metadata_is_required_and_bound(self):
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory)
            mutations = (
                lambda value: value["runtime"].update(model_manifest="/different/manifest.json"),
                lambda value: value["runtime"].update(interpreter_sha256="0" * 64),
            )
            for mutate in mutations:
                manifest = bundle_fixture(base)
                mutate(manifest)
                path = base / "manifest.json"
                path.write_text(json.dumps(manifest))
                with self.subTest(mutation=mutate), self.assertRaises(WorkerError):
                    validate_manifest(path, "speech")

    def test_config_hash_is_canonical_and_changes_with_controls(self):
        self.assertEqual(canonical_digest({"a":1,"b":2}),canonical_digest({"b":2,"a":1}))
        self.assertNotEqual(canonical_digest({"wet_mix":1}),canonical_digest({"wet_mix":0}))

    def test_inference_offline_guard_blocks_dns_and_udp(self):
        import socket
        from unittest.mock import patch
        with patch.object(socket,"getaddrinfo"), patch.object(socket,"gethostbyname"), patch.object(socket,"gethostbyname_ex"), \
             patch.object(socket,"create_connection"), patch.object(socket.socket,"connect"), \
             patch.object(socket.socket,"connect_ex"), patch.object(socket.socket,"sendto"):
            deny_network()
            with self.assertRaisesRegex(WorkerError,"offline"):
                socket.getaddrinfo("example.com",443)
            with socket.socket(socket.AF_INET,socket.SOCK_DGRAM) as connection:
                with self.assertRaisesRegex(WorkerError,"offline"):
                    connection.sendto(b"blocked",("127.0.0.1",9))

class SignalTests(unittest.TestCase):
    def test_resampling_absolute_impulse_alignment_and_length(self):
        import numpy as np
        for rate in (8000,16000,44100,48000,96000,192000):
            with self.subTest(rate=rate):
                signal = np.zeros((rate*2+37,2),dtype="float32")
                signal[rate,0] = 1
                signal[rate//2,1] = 1
                output = resample_exact(resample_exact(signal,rate,48000),48000,rate)[:len(signal)]
                self.assertEqual(output.shape,signal.shape)
                self.assertEqual(int(np.argmax(output[:,0])),rate)
                self.assertEqual(int(np.argmax(output[:,1])),rate//2)
                self.assertTrue(np.isfinite(output).all())

    def test_separation_packets_and_peaks(self):
        import numpy as np
        from runtime import worker
        from types import SimpleNamespace

        stride = worker.MAX_FRAME_BYTES // 8
        frames = 2 * stride + 3
        audio = np.linspace(-1, 1, frames * 2, dtype="float32").reshape(frames, 2)
        vocals = audio[:, ::-1]  # Strided stereo model result.
        audio[stride, 0] = -2
        audio[-1, 1] = 4
        source = SimpleNamespace(window=lambda left, right: audio[left:right], finish=lambda: "source")
        writes = []

        def write_pcm(stem, packet):
            self.assertTrue(packet.flags.c_contiguous)
            self.assertEqual(packet.dtype, np.dtype("<f4"))
            writes.append((stem, packet.tobytes()))

        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory)
            bundle_fixture(base, "separate", "melband_roformer_kim")
            request = {"operation":"separate", "sample_rate":8000, "channels":2, "frames":frames,
                       "model_manifest":str(base / "manifest.json")}
            with patch.object(worker, "build_engine", return_value=(8000, lambda samples: vocals)), \
                 patch.object(worker, "deny_network"), patch("common.importlib.metadata.version", return_value="1"), \
                 patch.dict(os.environ):
                _, report = worker._process_validated(
                    request, source, write_pcm, lambda *a, **kw: None, streaming=False)
                residual = audio - vocals
                expected = [(stem, samples[start:start+stride].astype("<f4", copy=False).tobytes())
                            for stem, samples in (("vocals", vocals), ("accompaniment", residual))
                            for start in range(0, frames, stride)]
                self.assertEqual(writes, expected)
                self.assertEqual(report["metrics"]["output_peaks"],
                                 {"vocals":float(np.max(np.abs(vocals))),
                                  "accompaniment":float(np.max(np.abs(residual)))})

@unittest.skipUnless(importlib.util.find_spec("numpy") and importlib.util.find_spec("soundfile"),
                     "NumPy and soundfile required for real WAV container behavior")
class ExplicitExportTests(unittest.TestCase):
    @unittest.skipUnless(importlib.util.find_spec("jsonschema"), "jsonschema required for event protocol validation")
    def test_explicit_dry_export_events_validate_against_protocol_schema(self):
        import subprocess
        import sys
        import jsonschema
        import numpy as np
        import soundfile as sf
        schema = json.loads((Path(__file__).parent / "runtime/event.schema.json").read_text())
        validator = jsonschema.Draft202012Validator(schema)
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory).resolve()
            bundle_fixture(base)
            source = base / "input.wav"
            sf.write(source, np.array([[0.125, -0.25], [1.25, -1.25]], dtype="float32"), 44100, subtype="FLOAT")
            request = {**export_request(), "input_path":str(source),
                       "output_dir":str(base / "result"), "model_manifest":str(base / "manifest.json"),
                       "parameters":{"wet_mix":0}}
            request_path = base / "request.json"
            request_path.write_text(json.dumps(request))
            result = subprocess.run([sys.executable, "-B", str(Path(__file__).parent / "export.py"),
                                     "--request", str(request_path)], capture_output=True, text=True, timeout=30)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            events = [json.loads(line) for line in result.stdout.splitlines()]
            self.assertEqual(events[-1]["type"], "complete")
            self.assertEqual((events[-1]["frames"], events[-1]["sample_rate"], events[-1]["channels"]), (2, 44100, 2))
            self.assertIn("copy", [event.get("stage") for event in events])
            for event in events:
                validator.validate(event)
            output, rate = sf.read(base / "result/speech.wav", dtype="float32", always_2d=True)
            source_pcm, source_rate = sf.read(source, dtype="float32", always_2d=True)
            np.testing.assert_array_equal(output.view("uint32"), source_pcm.view("uint32"))
            self.assertEqual(rate, source_rate)

    def test_invalid_export_controls_leave_source_and_destination_untouched(self):
        import numpy as np
        import soundfile as sf
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory).resolve()
            source = base / "input.wav"
            sf.write(source, np.zeros((8, 1), dtype="float32"), 8000, subtype="FLOAT")
            original = source.read_bytes()
            destination = base / "result"
            request = {**export_request(), "input_path":str(source), "output_dir":str(destination),
                       "model_manifest":str(base / "missing-manifest.json")}
            for fields in ({"parameters":{"wet_mix":2}}, {"threads":9}, {"unexpected":True},
                           {"parameters":{"wet_mix":0, "unknown":False}}):
                with self.subTest(fields=fields):
                    events = []
                    with self.assertRaises(WorkerError) as error:
                        process_export({**request, **fields}, lambda kind, **values: events.append((kind, values)))
                    self.assertEqual(error.exception.code, "invalid_request")
                    self.assertEqual(events, [])
                    self.assertFalse(destination.exists())
                    self.assertEqual(source.read_bytes(), original)

    def test_fractional_speech_blends_source_with_transformed_model_output(self):
        import numpy as np
        import soundfile as sf
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory).resolve()
            bundle_fixture(base)
            audio = np.linspace(-0.8, 0.8, 16014, dtype="float32").reshape(-1, 2)
            source = base / "input.wav"
            sf.write(source, audio, 8000, subtype="FLOAT")
            request = {**export_request(), "input_path":str(source),
                       "output_dir":str(base / "result"), "model_manifest":str(base / "manifest.json"),
                       "parameters":{"wet_mix":0.25}}
            def infer(samples):
                return samples * -0.5 + np.float32(0.125)
            with patch("runtime.worker.build_engine", return_value=(8000, infer)), \
                 patch("common.importlib.metadata.version", return_value="1"), \
                 patch("runtime.worker.deny_network"), patch("runtime.worker.CORE_SECONDS", 1), patch.dict(os.environ):
                process_export(request, lambda *args, **kwargs: None)
            output, rate = sf.read(base / "result/speech.wav", dtype="float32", always_2d=True)
            np.testing.assert_array_equal(output, audio * 0.75 + (audio * -0.5 + np.float32(0.125)) * 0.25)
            self.assertEqual(rate, 8000)
            report = json.loads((base / "result/result.json").read_text())
            self.assertFalse(report["processing"]["bypass"])
            self.assertTrue(report["processing"]["model_executed"])

    def test_dry_speech_copies_bounded_pcm_without_model_dependencies(self):
        import numpy as np
        import soundfile as sf
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory).resolve()
            bundle_fixture(base)
            source = base / "input.wav"
            for channels, rate in ((1, 8000), (2, 44100)):
                audio = np.linspace(-1.25, 1.25, (rate + 7) * channels, dtype="float32").reshape(-1, channels)
                audio[1, 0] = np.float32(-0.0)
                sf.write(source, audio, rate, subtype="FLOAT")
                destination = base / str(channels)
                request = {**export_request(), "input_path":str(source),
                           "output_dir":str(destination), "model_manifest":str(base / "manifest.json"),
                           "device":"cuda", "parameters":{"wet_mix":0}}
                events = []
                with patch("common.check_packages", side_effect=AssertionError("packages loaded")), \
                     patch("runtime.worker.build_engine", side_effect=AssertionError("model loaded")), \
                     patch("runtime.worker.resample_exact", side_effect=AssertionError("resampled")), \
                     patch("common.importlib.metadata.version", side_effect=AssertionError("dependency queried")), \
                     patch("runtime.worker.deny_network"), patch("runtime.worker.CORE_SECONDS", 1), patch.dict(os.environ), \
                     patch.object(sf.SoundFile, "read", autospec=True, side_effect=sf.SoundFile.read) as reads:
                    process_export(request, lambda kind, **fields: events.append((kind, fields)))
                output, output_rate = sf.read(destination / "speech.wav", dtype="float32", always_2d=True)
                np.testing.assert_array_equal(output.view("uint32"), audio.view("uint32"))
                requested = [call.args[1] for call in reads.call_args_list]
                self.assertTrue(all(0 < frames <= rate for frames in requested), requested)
                self.assertEqual(sum(requested), len(audio))
                buffers = [call.kwargs["out"] for call in reads.call_args_list]
                self.assertEqual(buffers[0].shape, (max(requested), channels))
                self.assertTrue(all(buffer is buffers[0] for buffer in buffers))
                self.assertEqual(output_rate, rate)
                self.assertEqual(events[-1][0], "complete")
                self.assertEqual(events[-1][1]["frames"], len(audio))
                self.assertNotIn("load", [fields.get("stage") for _, fields in events])
                report = json.loads((destination / "result.json").read_text())
                self.assertEqual(report["output_sha256"], {"speech":digest(destination / "speech.wav")})
                self.assertEqual(report["export_request_sha256"], canonical_digest(request))
                self.assertTrue(report["processing"]["bypass"])
                self.assertFalse(report["processing"]["model_executed"])
                self.assertIsNone(report["processing"]["resampling"])
                self.assertEqual(report["processing"]["context_seconds"], 0)
                self.assertEqual(report["frames"], len(audio))
                self.assertEqual(report["metrics"]["output_peaks"]["speech"], 1.25)
                expected_rms = float(np.sqrt(np.mean(np.square(audio.astype("float64")))))
                # Blocked einsum and dense sum have different reduction orders.
                np.testing.assert_allclose(report["metrics"]["input_rms"], expected_rms, rtol=1e-12, atol=1e-14)
                self.assertEqual(report["metrics"]["input_rms"], report["metrics"]["target_rms"])
                for metric in ("load_seconds", "inference_seconds", "resampling_seconds"):
                    self.assertEqual(report["metrics"][metric], 0)
                preserved = {path.name: path.read_bytes() for path in destination.iterdir()}
                rejected_events = []
                with patch("runtime.worker.deny_network"), patch.dict(os.environ):
                    with self.assertRaisesRegex(WorkerError, "already exist"):
                        process_export(request, lambda kind, **fields: rejected_events.append((kind, fields)))
                self.assertEqual(rejected_events, [])
                self.assertEqual({path.name: path.read_bytes() for path in destination.iterdir()}, preserved)

    def test_multichannel_speech_is_rejected_before_model_or_output_creation(self):
        import numpy as np
        import soundfile as sf
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory).resolve()
            bundle_fixture(base)
            source = base / "input.wav"
            sf.write(source, np.zeros((100, 3), dtype="float32"), 48000, subtype="FLOAT")
            original = source.read_bytes()
            destination = base / "result"
            for parameters in ({}, {"wet_mix":0}):
                with self.subTest(parameters=parameters):
                    request = {**export_request(), "input_path":str(source),
                               "output_dir":str(destination), "model_manifest":str(base / "manifest.json"),
                               "parameters":parameters}
                    with patch("common.check_packages"), \
                         patch("runtime.worker.build_engine", side_effect=AssertionError("model loaded")), \
                         patch("runtime.worker.deny_network"), patch.dict(os.environ):
                        with self.assertRaisesRegex(WorkerError, "multichannel downmix"):
                            process_export(request, lambda *args, **kwargs: None)
                    self.assertFalse(destination.exists())
                    self.assertEqual(source.read_bytes(), original)

    def test_encoded_report_boundary_and_completion_after_files_close(self):
        import export
        import numpy as np
        import soundfile as sf
        for extra in (0, 1):
            with self.subTest(extra=extra), tempfile.TemporaryDirectory() as directory:
                base = Path(directory).resolve()
                source, destination = base / "input.wav", base / "result"
                sf.write(source, np.array([0.25, -0.25], dtype="float32"), 8000, subtype="FLOAT")
                request = {**export_request(), "input_path":str(source), "output_dir":str(destination)}
                outputs = {"speech":str(destination / "speech.wav")}
                report = {"outputs":outputs, "note":"é", "output_sha256":{"speech":"0" * 64},
                          "export_request_sha256":canonical_digest(request)}
                empty_size = len((json.dumps(report, indent=2, allow_nan=False) + "\n").encode("utf-8"))
                report["note"] += "x" * (MAX_REPORT_BYTES-empty_size+extra)
                expected = (json.dumps(report, indent=2, allow_nan=False) + "\n").encode("utf-8")
                self.assertEqual(len(expected), MAX_REPORT_BYTES+extra)
                writers, report_files, events = [], [], []
                open_soundfile, open_path = sf.SoundFile, Path.open
                def soundfile(*args, **kwargs):
                    handle = open_soundfile(*args, **kwargs)
                    if kwargs.get("mode") == "w":
                        writers.append(handle)
                    return handle
                def path_open(path, *args, **kwargs):
                    handle = open_path(path, *args, **kwargs)
                    if path.name == "result.json":
                        report_files.append(handle)
                    return handle
                def process(control, admitted, write, emit, *, streaming):
                    self.assertFalse(streaming)
                    write("speech", admitted.window(0, 2))
                    admitted.finish()
                    completion = dict(outputs={"speech":True}, sample_rate=8000, channels=1, frames=2,
                                      model={"id":"fixture", "sha256":"fixture"})
                    return completion, {"outputs":{"speech":True}, "note":report["note"]}
                def emit(kind, **fields):
                    if kind == "complete":
                        self.assertTrue(writers and all(handle.closed for handle in writers))
                        self.assertTrue(report_files and all(handle.closed for handle in report_files))
                    events.append(kind)
                with patch("export.worker._process_validated", side_effect=process), \
                     patch.object(sf, "SoundFile", side_effect=soundfile), patch.object(Path, "open", path_open):
                    if extra:
                        with self.assertRaises(WorkerError) as error:
                            process_export(request, emit)
                        self.assertEqual(error.exception.code, "report_capacity")
                    else:
                        process_export(request, emit)
                self.assertTrue(writers and all(handle.closed for handle in writers))
                self.assertTrue(report_files and all(handle.closed for handle in report_files))
                if extra:
                    self.assertFalse(destination.exists())
                    self.assertNotIn("complete", events)
                else:
                    report["output_sha256"]["speech"] = digest(destination / "speech.wav")
                    self.assertEqual((destination / "result.json").read_bytes(),
                                     (json.dumps(report, indent=2, allow_nan=False) + "\n").encode("utf-8"))
                    self.assertEqual(events[-1], "complete")

    def test_dry_speech_rejects_invalid_controls_and_bad_samples(self):
        import numpy as np
        import soundfile as sf
        with tempfile.TemporaryDirectory() as directory:
            base = Path(directory).resolve()
            bundle_fixture(base)
            source = base / "input.wav"
            destination = base / "result"
            request = {**export_request(), "input_path":str(source),
                       "output_dir":str(destination), "model_manifest":str(base / "manifest.json"),
                       "parameters":{"wet_mix":0}}
            sf.write(source, np.zeros((8, 1), dtype="float32"), 8000, subtype="FLOAT")
            with self.assertRaises(WorkerError) as error:
                process_export({**request, "parameters":{"wet_mix":0, "post_filter":False}}, lambda *args, **kwargs: None)
            self.assertEqual(error.exception.code, "invalid_request")
            self.assertFalse(destination.exists())
            sf.write(source, np.full((8, 1), np.nan, dtype="float32"), 8000, subtype="FLOAT")
            with patch("runtime.worker.deny_network"), patch.dict(os.environ):
                with self.assertRaisesRegex(WorkerError, "nonfinite"):
                    process_export(request, lambda *args, **kwargs: None)
            self.assertFalse(destination.exists())

    def test_separation_uses_riff_when_each_stem_fits_even_if_total_exceeds_four_gib(self):
        import numpy as np
        import soundfile as sf
        from types import SimpleNamespace
        from unittest.mock import patch
        from export import FileInput

        class InspectedOutputs(Exception):
            pass

        scratch = ROOT / ".cache/neural/tests"
        scratch.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=scratch) as directory:
            base = Path(directory)
            source = base / "input.wav"
            sf.write(source, np.zeros((1, 2), dtype="float32"), 48000, subtype="FLOAT")
            manifest = base / "manifest.json"
            bundle_fixture(base, "separate", "melband_roformer_kim")
            destination = base / "result"
            request = {"version":1,"task_id":"riff-stems","operation":"separate","input_path":str(source),
                       "output_dir":str(destination),"model_manifest":str(manifest)}

            def inspect_outputs(*args, **kwargs):
                for stem in ("vocals", "accompaniment"):
                    with (destination / (stem + ".wav")).open("rb") as stream:
                        self.assertEqual(stream.read(4), b"RIFF")
                raise InspectedOutputs

            # Exercise real output writers before inference. Advertise a long
            # source only at admission, avoiding multi-GiB fixtures/model loads.
            open_source = FileInput.__init__
            def advertise_long_source(admitted, path, stack):
                open_source(admitted, path, stack)
                reader = admitted.reader
                admitted.reader = SimpleNamespace(
                    format=reader.format, subtype=reader.subtype,
                    samplerate=reader.samplerate, channels=reader.channels,
                    frames=2**28 + 1)
            with patch("runtime.worker._process_validated", side_effect=inspect_outputs), \
                 patch.object(FileInput, "__init__", advertise_long_source), \
                 patch("export.shutil.disk_usage", return_value=SimpleNamespace(free=16 * 1024**3)):
                with self.assertRaises(InspectedOutputs):
                    process_export(request, lambda *args, **kwargs: None)
            self.assertFalse(destination.exists())

    def test_large_report_does_not_expand_completion_and_preserves_audio(self):
        import io
        import sys
        import numpy as np
        import soundfile as sf
        from runtime import worker
        import export
        from contextlib import redirect_stdout
        from unittest.mock import patch

        scratch = ROOT / ".cache/neural/tests"
        scratch.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=scratch) as directory:
            base = Path(directory).resolve()
            source = base / "input.wav"
            audio = np.full((8001, 1), 0.25, dtype="float32")
            sf.write(source, audio, 8000, subtype="FLOAT")
            manifest = base / "manifest.json"
            bundle_fixture(base, provenance={"record":"x" * 70000})
            destination = base / "result"
            request = {**export_request(), "input_path":str(source),
                       "output_dir":str(destination), "model_manifest":str(manifest)}
            request_path = base / "request.json"
            request_path.write_text(json.dumps(request))
            stdout = io.StringIO()
            # Only inference is synthetic: admission, explicit WAV export,
            # reporting and the export adapter's JSONL serializer are real.
            with patch.object(worker, "build_engine", return_value=(8000, lambda samples: samples * 0.5)), \
                 patch.object(worker, "deny_network"), patch.object(worker, "CORE_SECONDS", 1), \
                 patch("common.importlib.metadata.version", return_value="1"), \
                 patch.dict(os.environ), patch.object(sys, "argv", ["export.py", "--request", str(request_path)]), \
                 redirect_stdout(stdout):
                self.assertEqual(export.main(), 0)
            lines = stdout.getvalue().splitlines()
            event = json.loads(lines[-1])
            self.assertEqual(event["type"], "complete")
            self.assertEqual(event["version"], worker.EVENT_VERSION)
            self.assertLess(len(lines[-1].encode("utf-8")) + 1, 65536)
            report_path = destination / "result.json"
            self.assertGreater(report_path.stat().st_size, 65536)
            report = json.loads(report_path.read_text())
            self.assertEqual(report["model"]["provenance"]["record"], "x" * 70000)
            self.assertEqual(report["source_sha256"], digest(source))
            output, rate = sf.read(destination / "speech.wav", dtype="float32", always_2d=True)
            self.assertEqual(rate, 8000)
            np.testing.assert_array_equal(output, audio * 0.5)


@unittest.skipUnless(os.environ.get("RIVU_SPEECH_MANIFEST"),"explicit prepared real speech model required")
class RealSpeechTests(unittest.TestCase):
    def test_full_strength_silence_exact_length_and_source_unchanged(self):
        import subprocess
        import sys
        import numpy as np
        import soundfile as sf
        scratch = ROOT / ".cache/neural/tests"
        scratch.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=scratch) as directory:
            base = Path(directory)
            source = base/"silence.wav"
            audio = np.zeros((44100+37,2),dtype="float32")
            sf.write(source,audio,44100,subtype="FLOAT")
            original_hash = digest(source)
            request = {"version":1,"task_id":"full-strength-silence","operation":"speech","input_path":str(source),
                       "output_dir":str(base/"result"),"model_manifest":os.environ["RIVU_SPEECH_MANIFEST"],
                       "threads":1,"parameters":{"wet_mix":1.0,"attenuation_limit_db":80}}
            request_path = base/"request.json"
            request_path.write_text(json.dumps(request))
            completed = subprocess.run([sys.executable,"-B",str(Path(__file__).with_name("export.py")),"--request",str(request_path)],
                                       capture_output=True,text=True,check=True,timeout=600)
            event = json.loads(completed.stdout.splitlines()[-1])
            self.assertEqual(event["type"],"complete")
            output,rate = sf.read(base / "result/speech.wav",dtype="float32",always_2d=True)
            self.assertEqual(rate,44100)
            np.testing.assert_array_equal(output,audio)
            self.assertEqual(digest(source),original_hash)

class RealSeparationTests(unittest.TestCase):
    def check_model(self, variable, model_id):
        manifest = os.environ.get(variable)
        if not manifest:
            self.skipTest("explicit prepared real separation model required: " + variable)
        import subprocess
        import sys
        import numpy as np
        import soundfile as sf
        scratch = ROOT / ".cache/neural/tests"
        scratch.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=scratch) as directory:
            base = Path(directory)
            rate = 48000
            # Distinct stereo signals, a partial final block, and impulses on
            # both sides of the outer core boundary exercise source-rate trim.
            time = np.arange(24*rate+37, dtype="float64") / rate
            audio = np.column_stack((0.1*np.sin(2*np.pi*233*time),
                                     0.07*np.sin(2*np.pi*617*time))).astype("float32")
            audio[24*rate-1, 0] = 1.5
            audio[24*rate+1, 1] = -1.25
            source = base / "input.wav"
            sf.write(source, audio, rate, subtype="FLOAT")
            source_hash = digest(source)
            request = {"version":1, "task_id":"real-separation", "operation":"separate",
                       "input_path":str(source), "output_dir":str(base/"result"),
                       "model_manifest":manifest, "threads":1, "parameters":{"overlap":0.75}}
            request_path = base / "request.json"
            request_path.write_text(json.dumps(request))
            completed = subprocess.run([sys.executable, "-B", str(Path(__file__).with_name("export.py")),
                                        "--request", str(request_path)],
                                       capture_output=True, text=True, check=True, timeout=1800)
            event = json.loads(completed.stdout.splitlines()[-1])
            self.assertEqual(event["type"], "complete")
            self.assertEqual(event["model"]["id"], model_id)
            self.assertEqual((event["sample_rate"], event["channels"], event["frames"]),
                             (rate, 2, len(audio)))
            stems = {}
            for name in ("vocals", "accompaniment"):
                stems[name], output_rate = sf.read(base / "result" / (name+".wav"), dtype="float32", always_2d=True)
                self.assertEqual(output_rate, rate)
                self.assertEqual(stems[name].shape, audio.shape)
                self.assertTrue(np.isfinite(stems[name]).all())
            np.testing.assert_array_equal(stems["accompaniment"].view("uint32"),
                                          (audio-stems["vocals"]).view("uint32"))
            self.assertEqual(digest(source), source_hash)
            report = json.loads((base / "result/result.json").read_text())
            for metric, samples in (("input_rms", audio), ("target_rms", stems["vocals"])):
                expected_rms = float(np.sqrt(np.mean(np.square(samples.astype("float64")))))
                np.testing.assert_allclose(report["metrics"][metric], expected_rms, rtol=1e-12, atol=1e-14)

    def test_kim_source_rate_stereo_boundary_and_exact_complement(self):
        self.check_model("RIVU_KIM_MANIFEST", "melband_roformer_kim")

if __name__ == "__main__":
    unittest.main()
