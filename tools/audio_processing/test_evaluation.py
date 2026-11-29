"""Deterministic evaluation contracts; no model, worker or download required."""
import copy
import hashlib
import json
import math
import io
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import zipfile
import numpy as np
import soundfile as sf

if __package__:
    from . import benchmark, evaluate, export
    from ..audio_quality import evaluate as quality, compare_separation, prepare_music, prepare_voicebank, run_classical
    from ..audio_quality.metric_core import projection_metrics, reconstruction_metrics, reconstruction_peak, score_difference, score_summary
    from ..audio_quality.music_manifest import music_records
else:
    import benchmark
    import evaluate
    import export
    from audio_quality import evaluate as quality, compare_separation, prepare_music, prepare_voicebank, run_classical
    from audio_quality.metric_core import projection_metrics, reconstruction_metrics, reconstruction_peak, score_difference, score_summary
    from audio_quality.music_manifest import music_records


def worker_with_source_hash(source_hash):
    def worker(command, **kwargs):
        request = json.loads(Path(command[-1]).read_text())
        destination = Path(request["output_dir"])
        destination.mkdir()
        (destination / "result.json").write_text(json.dumps({} if source_hash is None else {"source_sha256":source_hash}))
        event = {"version":export.worker.EVENT_VERSION, "type":"complete", "task_id":request["task_id"]}
        return subprocess.CompletedProcess(command, 0, json.dumps(event) + "\n", "")
    return worker


def export_evidence(request, outputs):
    return {"outputs":outputs, "export_request_sha256":export.common.canonical_digest(request),
            "output_sha256":{stem:quality.identity(path)["sha256"] for stem, path in outputs.items()}}


def replace_after_decode(target, *, in_place=False):
    read_audio = sf.SoundFile.read
    def read_and_replace(reader, *args, **kwargs):
        data = read_audio(reader, *args, **kwargs)
        if Path(reader.name.name) == target:
            if in_place:
                old_mtime = target.stat().st_mtime_ns
                sf.write(target, data * 0.75, reader.samplerate, subtype="FLOAT")
                # Deterministic even on a filesystem with coarse timestamps.
                os.utime(target, ns=(old_mtime, old_mtime - 2_000_000_000))
            else:
                replacement = target.with_suffix(".replacement.wav")
                sf.write(replacement, data * 0.75, reader.samplerate, subtype="FLOAT")
                replacement.replace(target)
        return data
    return patch.object(sf.SoundFile, "read", read_and_replace)


class MetricSemanticsTests(unittest.TestCase):
    def scores(self, reference, estimate):
        ref = np.asarray(reference, dtype="float64")
        est = np.asarray(estimate, dtype="float64")
        processing = benchmark.PreparedReference(ref[:, None], 8000).score(est[:, None])
        paired = quality.channel_metrics(quality.PreparedChannel(ref), est)
        self.assertEqual(processing["absolute_snr_db"], paired["snr_db"])
        self.assertEqual(processing["si_sdr_db"][0], paired["si_sdr_db"])
        self.assertEqual(processing["reference_gain"][0], paired["least_squares_reference_gain"])
        json.dumps([processing, paired], allow_nan=False)
        return paired

    def test_silence_and_constant_reference_are_not_zero_scores(self):
        for estimate in ([0, 0, 0, 0], [1, -1, 1, -1]):
            scores = self.scores([0, 0, 0, 0], estimate)
            self.assertIsNone(scores["snr_db"])
            self.assertIsNone(scores["si_sdr_db"])
            self.assertIsNone(scores["least_squares_reference_gain"])
        scores = self.scores([1, 1, 1, 1], [1, 1, 1, 1])
        self.assertEqual(scores["snr_db"], "infinity")
        self.assertIsNone(scores["si_sdr_db"])
        self.assertIsNone(scores["least_squares_reference_gain"])

    def test_exact_reconstruction_and_zero_output(self):
        reference = [-1, 1, -1, 1]
        exact = self.scores(reference, reference)
        self.assertEqual(exact["snr_db"], "infinity")
        self.assertEqual(exact["si_sdr_db"], "infinity")
        self.assertEqual(exact["least_squares_reference_gain"], 1)
        silent = self.scores(reference, [0, 0, 0, 0])
        self.assertEqual(silent["snr_db"], 0)
        self.assertIsNone(silent["si_sdr_db"])
        self.assertEqual(silent["least_squares_reference_gain"], 0)

    def test_finite_formula_and_extreme_finite_ratio(self):
        scores = self.scores([-1, 1, -1, 1], [-0.5, 1.5, -1.5, 0.5])
        self.assertAlmostEqual(scores["snr_db"], 10 * math.log10(4))
        self.assertAlmostEqual(scores["si_sdr_db"], 10 * math.log10(4))
        self.assertEqual(scores["least_squares_reference_gain"], 1)
        self.assertEqual(quality.db_ratio(1e300, 1e-300), 6000)

    def test_stereo_side_rms_uses_normalized_mid_side_convention(self):
        reference = np.tile([[0.75, -0.25], [-0.75, 0.25]], (80, 1))
        estimate = reference*0.5
        measured = benchmark.PreparedReference(reference, 8000).score(estimate)
        self.assertEqual(measured["reference_side_rms"], 0.5)
        self.assertEqual(measured["output_side_rms"], 0.25)
        self.assertEqual(measured["reference_side_rms"], quality.stereo_metrics(reference)["side_rms"])
        self.assertEqual(measured["output_side_rms"], quality.stereo_metrics(estimate)["side_rms"])

    def test_blocked_metrics_match_dense_formulas_across_block_boundaries(self):
        count = 2*65536+37
        time = np.arange(count, dtype="float64")
        reference = np.column_stack((np.sin(time/17), np.cos(time/31)))
        estimate = reference*0.8 + np.column_stack((np.sin(time/7), np.cos(time/11)))*0.03
        measured = benchmark.PreparedReference(reference, 8000).score(estimate, core_seconds=1)
        error = estimate-reference
        self.assertAlmostEqual(measured["absolute_snr_db"], 10*np.log10(np.sum(reference**2)/np.sum(error**2)), places=11)
        # Dense and blocked reductions differ in summation order; use relative
        # tolerances for linear metrics rather than fixed decimal places.
        np.testing.assert_allclose(measured["rms_error"], np.sqrt(np.mean(error**2)), rtol=1e-12, atol=1e-14)
        for channel in range(2):
            ref = reference[:,channel]-reference[:,channel].mean()
            est = estimate[:,channel]-estimate[:,channel].mean()
            gain = np.dot(ref, est)/np.dot(ref, ref)
            target = gain*ref
            expected = 10*np.log10(np.dot(target, target)/np.dot(est-target, est-target))
            self.assertAlmostEqual(measured["si_sdr_db"][channel], expected, places=11)
            np.testing.assert_allclose(measured["reference_gain"][channel], gain, rtol=1e-12, atol=1e-14)
        complement = reference-estimate
        self.assertEqual(reconstruction_metrics(reference, estimate, complement), (0.0, 0.0))
        residual = np.zeros_like(reference)
        residual[:65536, 0] = 0.125
        residual[65536:2*65536, 1] = -0.25
        residual[2*65536:, 0] = 0.75
        rms, peak = reconstruction_metrics(reference, estimate, complement-residual)
        self.assertEqual(reconstruction_peak(reference, estimate, complement-residual), peak)
        np.testing.assert_allclose((rms, peak),
                                   (np.sqrt(np.mean(residual**2)), np.max(np.abs(residual))),
                                   rtol=1e-12, atol=1e-14)

    def test_prepared_reference_preserves_weak_frames_and_per_output_boundaries(self):
        rate = 1000
        width = rate//50
        levels = np.tile([0, 1e-8, 0.001, 0.04, 0.04, 0.05, 0.06, 0.5, 1], 200)
        mono = np.repeat(levels, width) * np.tile([-1, 1], len(levels)*width//2)
        reference = np.column_stack((mono, -mono*0.5))
        # An incomplete, loud tail must not participate in weak-frame selection.
        reference = np.concatenate((reference, np.full((7, 2), 100.0)))
        prepared = benchmark.PreparedReference(reference, rate)
        energies = np.mean(reference[:len(mono)].reshape(-1, width, 2)**2, axis=(1, 2))
        active = energies > max(float(energies.max())*1e-3, 1e-14)
        weak = active & (energies <= np.quantile(energies[active], 0.2))
        target = reference[:len(mono)].reshape(-1, width, 2)[weak]
        for core, estimate in ((1, reference*0.7 + 0.003), (2, reference*0.9 - 0.007)):
            measured = prepared.score(estimate, core_seconds=core)
            output = estimate[:len(mono)].reshape(-1, width, 2)[weak]
            residual = output-target
            self.assertAlmostEqual(measured["weak_active_frame_snr_db"],
                                   10*np.log10(np.sum(target**2)/np.sum(residual**2)), places=11)
            np.testing.assert_allclose(measured["weak_active_frame_reference_gain"],
                                       np.sum((target+residual)*target)/np.sum(target**2),
                                       rtol=1e-12, atol=1e-14)
            error = estimate-reference
            expected_jumps = [np.max(np.abs(error[i]-error[i-1]))
                              for i in range(core*rate, len(reference), core*rate)]
            np.testing.assert_array_equal(measured["outer_boundary_error_jumps"], expected_jumps)
            for prefix, audio in (("reference", reference), ("output", estimate)):
                left, right = audio.T
                expected = np.dot(left, right)/(np.sqrt(np.dot(left, left))*np.sqrt(np.dot(right, right)))
                np.testing.assert_allclose(measured[prefix+"_lr_coherence"], expected,
                                           rtol=1e-12, atol=1e-14)
        with self.assertRaisesRegex(ValueError, "channel or frame mismatch"):
            prepared.score(reference[:-1])

    def test_lag_search_preserves_sign_and_clips_to_short_inputs(self):
        reference = np.zeros((8, 1))
        reference[3] = 1
        prepared = benchmark.PreparedReference(reference, 8000)
        for shift in (-2, 0, 4):
            with self.subTest(shift=shift):
                estimate = np.zeros_like(reference)
                estimate[3 + shift] = 1
                self.assertEqual(prepared.score(estimate)["estimated_lag_samples"], shift)

    def test_projection_and_reconstruction_never_cast_whole_track(self):
        class BoundedCast(np.ndarray):
            def astype(self, *args, **kwargs):
                if len(self) > 65536:
                    raise AssertionError("whole-track float64 conversion")
                return super().astype(*args, **kwargs)
        reference = np.arange(2*65536+37, dtype="float32").view(BoundedCast)
        estimate = reference*0.5
        score, gain = projection_metrics(reference, estimate)
        self.assertEqual(score, "infinity")
        self.assertEqual(gain, 0.5)
        self.assertEqual(reconstruction_metrics(reference, estimate, estimate), (0.0, 0.0))


    def test_extended_scores_and_aggregation_stay_json_safe(self):
        for output, baseline, expected in (
            (4, 1, 3), (None, 1, None), (1, None, None),
            ("infinity", "infinity", None), ("infinity", 1, "infinity"),
            (1, "infinity", "-infinity"),
        ):
            self.assertEqual(score_difference(output, baseline), expected)
        summary = score_summary([None, "-infinity", 2, "infinity"])
        self.assertEqual(summary["median"], 2)
        self.assertEqual(summary["min"], "-infinity")
        self.assertEqual(summary["max"], "infinity")
        self.assertEqual(summary["undefined_count"], 1)
        mixed = score_summary(["-infinity", "infinity"])
        self.assertIsNone(mixed["median"])
        self.assertIsNone(score_summary([None])["median"])
        json.dumps([summary, mixed], allow_nan=False)


class MusicIdentityTests(unittest.TestCase):
    def prepare(self, root, inputs, diagnostic):
        argv = ["prepare_music.py", *map(str, inputs), "--output", str(root),
                "--provenance", "deterministic test", "--diagnostic-source", str(diagnostic)]
        def decode(command, **kwargs):
            target = Path(command[-1]).parent
            value = hashlib.sha256(Path(command[command.index("-i") + 1]).read_bytes()).digest()[0] / 512
            for stem, factor in (("mixture", 1.5), ("vocals", 1), ("accompaniment", 0.5)):
                sf.write(target / (stem + ".wav"), np.array([[value, -value], [-value, value]]) * factor,
                         8000, subtype="FLOAT")
        with patch.object(sys, "argv", argv), patch.object(prepare_music.subprocess, "run", side_effect=decode), patch("builtins.print"):
            prepare_music.main()
        return json.loads((root / "manifest.json").read_text())

    def test_input_reordering_and_content_rename_preserve_membership(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            diagnostic = base / "known-erratum.stem.mp4"
            ordinary = base / "ordinary.stem.mp4"
            renamed = base / "renamed.stem.mp4"
            diagnostic.write_bytes(b"diagnostic content")
            renamed.write_bytes(diagnostic.read_bytes())
            ordinary.write_bytes(b"ordinary content")
            before = self.prepare(base / "before", [diagnostic, ordinary, renamed], diagnostic)
            after = self.prepare(base / "after", [ordinary, renamed, diagnostic], renamed)
            def membership(manifest, root):
                return {record["sha256"]:record["diagnostic_only"] for _, record in music_records(manifest, root)}
            self.assertEqual(membership(before, base / "before"), membership(after, base / "after"))
            self.assertFalse(after["records"][0]["diagnostic_only"])
            primary = [record[-1]["sha256"] for record in evaluate.cases("music", base / "after", set()) if not record[-2]]
            self.assertEqual(primary, [hashlib.sha256(ordinary.read_bytes()).hexdigest()])

    def test_missing_or_conflicting_identity_is_not_assumed_clean(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "track-00").mkdir()
            record = {"source":"renamable.stem.mp4", "sha256":"a"*64,
                      "directory":"track-00", "diagnostic_only":False,
                      "float":{stem:{"sha256":"b"*64, "bytes":100} for stem in ("mixture", "vocals", "accompaniment")}}
            valid = {"schema":2, "records":[record]}
            music_records(valid, root)
            for field in ("source", "sha256", "diagnostic_only", "float"):
                invalid = copy.deepcopy(valid)
                del invalid["records"][0][field]
                with self.assertRaises(ValueError):
                    music_records(invalid, root)
            for stem in ("mixture", "vocals", "accompaniment"):
                invalid = copy.deepcopy(valid)
                del invalid["records"][0]["float"][stem]
                with self.assertRaisesRegex(ValueError, "prepared float"):
                    music_records(invalid, root)
            with self.assertRaisesRegex(ValueError, "re-prepare"):
                music_records({"schema":1, "records":[record]}, root)
            (root / "track-01").mkdir()
            conflict = {**record, "directory":"track-01", "diagnostic_only":True}
            with self.assertRaisesRegex(ValueError, "conflicting"):
                music_records({"schema":2, "records":[record, conflict]}, root)

    def test_original_and_relocated_prepared_music_preserve_diagnostic_membership(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            sources = [base / name for name in ("erratum.mp4", "ordinary.mp4")]
            for index, source in enumerate(sources):
                source.write_bytes(bytes([index + 1]))
            root = base / "prepared"
            self.prepare(root, sources, sources[0])
            for source in sources:
                source.unlink()
            for relocated in (False, True):
                if relocated:
                    moved = base / "relocated"
                    root.rename(moved)
                    root = moved
                model = base / "model.json"
                model.write_text(json.dumps({"operation":"separate"}))
                output = root / ("evaluation-moved" if relocated else "evaluation-original")
                def worker(command, **kwargs):
                    request = json.loads(Path(command[-1]).read_text())
                    folder = Path(request["input_path"]).parent
                    destination = Path(request["output_dir"])
                    destination.mkdir()
                    outputs = {}
                    for stem in ("vocals", "accompaniment"):
                        path = destination / (stem + ".wav")
                        shutil.copyfile(folder / path.name, path)
                        outputs[stem] = str(path)
                    result = {"source_sha256":evaluate.digest(request["input_path"]), **export_evidence(request, outputs),
                              "processing":{"core_seconds":1}, "metrics":{"real_time_factor":1}}
                    (destination / "result.json").write_text(json.dumps(result))
                    event = {"version":export.worker.EVENT_VERSION, "type":"complete", "task_id":request["task_id"]}
                    return subprocess.CompletedProcess(command, 0, json.dumps(event) + "\n", "")
                argv = ["evaluate.py", "--kind", "music", "--corpus-root", str(root),
                        "--model-manifest", str(model), "--output-dir", str(output)]
                with patch.object(sys, "argv", argv), patch.object(evaluate.subprocess, "run", side_effect=worker), patch("builtins.print"):
                    evaluate.main()
                report = json.loads((output / "report.json").read_text())
                self.assertEqual([run["diagnostic_only"] for run in report["runs"]], [True, False])
                self.assertEqual(report["summary"]["primary_cases"], 1)
                self.assertEqual(report["runs"][0]["corpus_source"]["sha256"], hashlib.sha256(bytes([1])).hexdigest())

    def test_swapped_complete_music_triplets_fail_before_model(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            sources = [base / "a.mp4", base / "b.mp4"]
            for index, source in enumerate(sources):
                source.write_bytes(bytes([index + 1]))
            root = base / "prepared"
            self.prepare(root, sources, sources[0])
            for stem in ("mixture", "vocals", "accompaniment"):
                left, right = (root / directory / (stem + ".wav") for directory in ("track-00", "track-01"))
                first, second = left.read_bytes(), right.read_bytes()
                left.write_bytes(second)
                right.write_bytes(first)
            model = base / "model.json"
            model.write_text(json.dumps({"operation":"separate"}))
            argv = ["evaluate.py", "--kind", "music", "--corpus-root", str(root),
                    "--model-manifest", str(model), "--output-dir", str(root / "evaluation")]
            with patch.object(sys, "argv", argv), patch.object(evaluate.subprocess, "run") as worker:
                with self.assertRaisesRegex(ValueError, "prepared corpus identity mismatch"):
                    evaluate.main()
                worker.assert_not_called()
            self.assertFalse((root / "evaluation" / "track-00-request.json").exists())


class PairedCorpusIdentityTests(unittest.TestCase):
    def prepare(self, base):
        archives = {}
        for kind, factor in (("clean", 1), ("noisy", 1.5)):
            archive = base / (kind + ".zip")
            samples = np.sin(np.arange(512, dtype="float32") * 0.125) * 0.25 * factor
            stream = io.BytesIO()
            sf.write(stream, samples, 48000, format="WAV", subtype="PCM_16")
            with zipfile.ZipFile(archive, "w") as output:
                output.writestr(kind + "_testset_wav/p232_001.wav", stream.getvalue())
            archives[kind] = archive
        root = base / "prepared"
        argv = ["prepare_voicebank.py", "--clean-zip", str(archives["clean"]),
                "--noisy-zip", str(archives["noisy"]), "--output", str(root)]
        with patch.object(sys, "argv", argv), patch.object(prepare_voicebank, "UTTERANCES", ["p232_001.wav"]), patch("builtins.print"):
            prepare_voicebank.main()
        for archive in archives.values():
            archive.unlink()
        model = base / "model.json"
        model.write_text(json.dumps({"operation":"speech"}))
        return root, model

    def evaluate_until_model(self, root, model, output, reject=False):
        argv = ["evaluate.py", "--kind", "paired", "--corpus-root", str(root),
                "--model-manifest", str(model), "--output-dir", str(output)]
        with patch.object(sys, "argv", argv), patch.dict(sys.modules, {"pystoi":SimpleNamespace(stoi=None)}), \
                patch("importlib.metadata.version", return_value="fixture"), \
                patch.object(evaluate.subprocess, "run", side_effect=RuntimeError("model boundary reached")) as worker:
            if reject:
                with self.assertRaisesRegex(ValueError, "prepared corpus identity mismatch"):
                    evaluate.main()
                worker.assert_not_called()
                self.assertFalse((output / "p232_001-request.json").exists())
            else:
                with self.assertRaisesRegex(RuntimeError, "model boundary reached"):
                    evaluate.main()
                worker.assert_called_once()

    def test_original_and_relocated_prepared_pairs_need_no_original_archive(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            root, model = self.prepare(base)
            self.evaluate_until_model(root, model, base / "original-evaluation")
            moved = base / "moved"
            root.rename(moved)
            self.evaluate_until_model(moved, model, base / "moved-evaluation")

    def test_replaced_clean_or_noisy_pcm_fails_before_model(self):
        for kind in ("clean", "noisy"):
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as temporary:
                base = Path(temporary)
                root, model = self.prepare(base)
                path = root / kind / "p232_001.wav"
                audio, rate = sf.read(path)
                sf.write(path, audio * 0.5, rate, subtype="FLOAT")
                self.evaluate_until_model(root, model, base / "evaluation", reject=True)

    def test_incomplete_legacy_pair_manifest_is_rejected(self):
        with tempfile.TemporaryDirectory() as temporary:
            base = Path(temporary)
            root, _ = self.prepare(base)
            valid = json.loads((root / "manifest.json").read_text())
            for kind in ("clean", "noisy"):
                invalid = copy.deepcopy(valid)
                del invalid["records"][0][kind]["float"]
                (root / "manifest.json").write_text(json.dumps(invalid))
                with self.assertRaisesRegex(ValueError, "prepared float"):
                    list(evaluate.cases("paired", root, set()))
            (root / "manifest.json").write_text("{}")
            with self.assertRaisesRegex(ValueError, "re-prepare"):
                list(evaluate.cases("paired", root, set()))


class CaseSelectionTests(unittest.TestCase):
    def corpus(self, root, kind):
        root.mkdir()
        samples = np.tile([[0.25, -0.125], [-0.25, 0.125]], (8, 1))
        records = []
        for index in range(2):
            if kind == "synthetic":
                folder = root / ("speech-" + str(index))
                folder.mkdir()
                for condition in ("clean", "white_+0dB", "not-canonical"):
                    sf.write(folder / (condition + ".wav"), samples, 8000, subtype="FLOAT")
                case = lambda name: {"path": name, "sha256": hashlib.sha256((folder / name).read_bytes()).hexdigest()}
                (folder / "manifest.json").write_text(json.dumps({"schema":2,
                    "reference":case("clean.wav"), "cases":[case("white_+0dB.wav")]}))
            elif kind == "paired":
                name = "p232_00" + str(index) + ".wav"
                record = {"utterance":name}
                for stem in ("clean", "noisy"):
                    (root / stem).mkdir(exist_ok=True)
                    path = root / stem / name
                    sf.write(path, samples, 8000, subtype="FLOAT")
                    record[stem] = {"float":quality.identity(path)}
                records.append(record)
            else:
                folder = root / ("track-0" + str(index))
                folder.mkdir()
                identities = {}
                for stem in ("mixture", "vocals", "accompaniment"):
                    path = folder / (stem + ".wav")
                    sf.write(path, samples, 8000, subtype="FLOAT")
                    identities[stem] = quality.identity(path)
                records.append({"directory":folder.name, "source":"source-" + str(index),
                                "sha256":str(index) * 64, "diagnostic_only":index == 0,
                                "float":identities})
        if kind != "synthetic":
            (root / "manifest.json").write_text(json.dumps({"schema":1 if kind == "paired" else 2,
                                                           "records":records}))
        return {"synthetic":"white_+0dB", "paired":"p232_001", "music":"track-01"}[kind]

    def test_selectors_use_existing_identities_and_preserve_synthetic_groups(self):
        for kind in ("synthetic", "paired", "music"):
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary) / "corpus"
                selector = self.corpus(root, kind)
                all_cases = list(evaluate.cases(kind, root, set()))
                selected = list(evaluate.cases(kind, root, {selector}))
                self.assertEqual(len(all_cases), 4 if kind == "synthetic" else 2)
                self.assertEqual([record[0] for record in selected],
                                 ["speech-0-white_+0dB", "speech-1-white_+0dB"]
                                 if kind == "synthetic" else [selector])
                for selectors in ({"missing"}, {selector, "missing"}):
                    with self.assertRaisesRegex(ValueError, "unknown " + kind + " case selection: missing"):
                        list(evaluate.cases(kind, root, selectors))

    def test_unknown_cli_selection_rejects_before_output_or_worker(self):
        for kind in ("synthetic", "paired", "music"):
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as temporary:
                base = Path(temporary)
                root = base / "corpus"
                selector = self.corpus(root, kind)
                output = base / "evaluation"
                argv = ["evaluate.py", "--kind", kind, "--corpus-root", str(root),
                        "--model-manifest", str(base / "unopened-model.json"),
                        "--output-dir", str(output), "--case", selector, "--case", "missing"]
                with patch.object(sys, "argv", argv), patch.object(evaluate.subprocess, "run") as worker, \
                        patch.object(sys, "stderr", io.StringIO()) as stderr:
                    with self.assertRaises(SystemExit) as error:
                        evaluate.main()
                    self.assertEqual(error.exception.code, 2)
                    self.assertIn("unknown " + kind + " case selection: missing", stderr.getvalue())
                    worker.assert_not_called()
                self.assertFalse(output.exists())

    def test_paired_and_music_cli_only_admit_selected_identity(self):
        for kind in ("paired", "music"):
            for corrupt in (False, True):
                with self.subTest(kind=kind, corrupt=corrupt), tempfile.TemporaryDirectory() as temporary:
                    base = Path(temporary)
                    root = base / "corpus"
                    selector = self.corpus(root, kind)
                    model = base / "model.json"
                    model.write_text(json.dumps({"operation":"speech" if kind == "paired" else "separate"}))
                    output = base / "evaluation"
                    source = root / "noisy" / (selector + ".wav") if kind == "paired" else root / selector / "mixture.wav"
                    if corrupt:
                        audio, rate = sf.read(source)
                        sf.write(source, audio * 0.5, rate, subtype="FLOAT")
                    argv = ["evaluate.py", "--kind", kind, "--corpus-root", str(root),
                            "--model-manifest", str(model), "--output-dir", str(output), "--case", selector]
                    with patch.object(sys, "argv", argv), \
                            patch.dict(sys.modules, {"pystoi":SimpleNamespace(stoi=None)}), \
                            patch("importlib.metadata.version", return_value="fixture"), \
                            patch.object(evaluate.subprocess, "run", side_effect=RuntimeError("model boundary reached")) as worker:
                        if corrupt:
                            with self.assertRaisesRegex(ValueError, "prepared corpus identity mismatch"):
                                evaluate.main()
                            worker.assert_not_called()
                        else:
                            with self.assertRaisesRegex(RuntimeError, "model boundary reached"):
                                evaluate.main()
                            worker.assert_called_once()
                            request = json.loads(Path(worker.call_args.args[0][-1]).read_text())
                            self.assertEqual(request["task_id"], selector)
                            self.assertEqual(Path(request["input_path"]), source)
                            self.assertEqual(sorted(path.name for path in output.iterdir()), [selector + "-request.json"])

    def test_cli_rejects_overlong_input_before_pcm_read(self):
        for kind, operation in (("paired", "speech"), ("music", "separate")):
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as temporary:
                base = Path(temporary)
                root = base / "corpus"
                selector = self.corpus(root, kind)
                source = root / "noisy" / (selector + ".wav") if kind == "paired" else root / selector / "mixture.wav"
                sf.write(source, np.zeros((8001, 2), dtype="float32"), 8000, subtype="FLOAT")
                model = base / "model.json"
                model.write_text(json.dumps({"operation": operation}))
                argv = ["evaluate.py", "--kind", kind, "--corpus-root", str(root),
                        "--model-manifest", str(model), "--output-dir", str(base / "evaluation"), "--case", selector]
                with patch.object(sys, "argv", argv), \
                        patch.dict(sys.modules, {"pystoi": SimpleNamespace(stoi=None)}), \
                        patch("importlib.metadata.version", return_value="fixture"), \
                        patch.object(evaluate, "MAX_SECONDS", 1), \
                        patch.object(sf.SoundFile, "read") as read, \
                        patch.object(evaluate.subprocess, "run") as worker:
                    with self.assertRaisesRegex(ValueError, "input duration"):
                        evaluate.main()
                    read.assert_not_called()
                    worker.assert_not_called()

    def test_selection_does_not_bypass_corpus_membership_validation(self):
        for kind in ("paired", "music"):
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary) / "corpus"
                selector = self.corpus(root, kind)
                if kind == "paired":
                    (root / "noisy" / "p232_000.wav").unlink()
                else:
                    (root / "track-00").rename(root / "unlisted-track")
                with self.assertRaisesRegex(ValueError, "differ from prepared"):
                    list(evaluate.cases(kind, root, {selector}))


class ClassicalSummaryTests(unittest.TestCase):
    def row(self, output, baseline, mode="stationary", noise_kind="white_0dB"):
        return {"mode":mode, "noise_kind":noise_kind,
                "metrics_by_channel":[{"si_sdr_db":output}],
                "baseline_metrics_by_channel":[{"si_sdr_db":baseline}]}

    def test_finite_infinite_and_undefined_improvements(self):
        rows = [self.row(4, 1), self.row(1, 4), self.row(None, 1),
                self.row(1, None), self.row("infinity", "infinity"),
                self.row("infinity", 1), self.row(1, "infinity"),
                self.row(-100, 0, noise_kind="clean")]
        summary = run_classical.summarize_reports(rows)
        stationary = summary["stationary"]
        self.assertEqual(stationary["cases"], 7)
        self.assertEqual(stationary["degraded_cases"], 2)
        self.assertEqual(stationary["median_si_sdr_improvement_db"], 0)
        self.assertEqual(stationary["min_si_sdr_improvement_db"], "-infinity")
        self.assertEqual(stationary["max_si_sdr_improvement_db"], "infinity")
        self.assertEqual(stationary["si_sdr_improvement_counts"], {
            "defined_count":4, "undefined_count":3,
            "positive_infinity_count":1, "negative_infinity_count":1})
        self.assertEqual(summary["profile"]["cases"], 0)
        self.assertIsNone(summary["profile"]["median_si_sdr_improvement_db"])
        json.dumps(summary, allow_nan=False)

    def test_all_undefined_and_opposite_infinite_medians(self):
        summary = run_classical.summarize_reports([
            self.row(None, "infinity"),
            self.row("infinity", 1, mode="adaptive"),
            self.row(1, "infinity", mode="adaptive")])
        self.assertEqual(summary["stationary"]["degraded_cases"], 0)
        self.assertIsNone(summary["stationary"]["median_si_sdr_improvement_db"])
        self.assertEqual(summary["stationary"]["si_sdr_improvement_counts"]["undefined_count"], 1)
        self.assertIsNone(summary["adaptive"]["median_si_sdr_improvement_db"])
        self.assertEqual(summary["adaptive"]["degraded_cases"], 1)
        json.dumps(summary, allow_nan=False)


class EvaluationIdentityTests(unittest.TestCase):
    def music_corpus(self, root):
        folder = root / "track-00"
        folder.mkdir()
        audio = np.sin(np.arange(512, dtype="float32")[:, None] * 0.125) * np.array([[0.25, 0.125]], dtype="float32")
        for name, data in (("vocals", audio), ("mixture", audio * 1.5), ("accompaniment", audio * 0.5)):
            sf.write(folder / (name + ".wav"), data, 8000, subtype="FLOAT")
        (root / "manifest.json").write_text(json.dumps({"schema":2, "records":[{
            "directory":"track-00", "source":"original.mp4", "sha256":"a"*64, "diagnostic_only":False,
            "float":{stem:quality.identity(folder / (stem + ".wav"))
                     for stem in ("mixture", "vocals", "accompaniment")}}]}))
        model = root / "model.json"
        model.write_text(json.dumps({"operation":"separate"}))
        argv = ["evaluate.py", "--kind", "music", "--corpus-root", str(root),
                "--model-manifest", str(model), "--output-dir", str(root / "evaluation")]
        return folder, audio, argv

    def test_each_loaded_corpus_pcm_rejects_replacement_during_decode(self):
        for stem in ("mixture", "vocals", "accompaniment"):
            with self.subTest(stem=stem), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                folder, _, argv = self.music_corpus(root)
                target = folder / (stem + ".wav")
                with patch.object(sys, "argv", argv), replace_after_decode(target):
                    with self.assertRaisesRegex(ValueError, "audio changed while loading"):
                        evaluate.main()
                self.assertFalse((root / "evaluation" / "track-00-request.json").exists())

    def test_separation_comparison_rejects_changed_reference_or_mixture(self):
        for stem in ("mixture", "vocals"):
            with self.subTest(stem=stem), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                folder, _, _ = self.music_corpus(root)
                target = folder / (stem + ".wav")
                args = SimpleNamespace(mixture=folder / "mixture.wav", reference=folder / "vocals.wav",
                                       provenance="test corpus", result=[])
                with replace_after_decode(target):
                    with self.assertRaisesRegex(ValueError, "audio changed while loading"):
                        compare_separation.compare(args)

    def test_separation_comparison_accepts_reports_through_the_export_byte_limit(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            folder, audio, _ = self.music_corpus(root)
            mixture = folder / "mixture.wav"
            outputs = {stem:str(folder / (stem + ".wav")) for stem in ("vocals", "accompaniment")}
            result = {"source_sha256":quality.identity(mixture)["sha256"], **export_evidence({"operation":"separate"}, outputs),
                      "sample_rate":8000, "frames":len(audio), "channels":2,
                      "model":{}, "request_sha256":"request", "worker_sha256":"worker",
                      "packages":{}, "device":"cpu", "threads":1, "processing":{}, "metrics":{}}
            path = root / "result.json"
            report_bytes = json.dumps(result).encode("utf-8")
            args = SimpleNamespace(mixture=mixture, reference=folder / "vocals.wav",
                                   provenance="test corpus", result=[path])
            selected = report_bytes.ljust(8 * 1024**2 - 1) + b"\n"
            path.write_bytes(selected)
            report = compare_separation.compare(args)
            self.assertEqual(report["models"][0]["worker_result"], {
                "path":str(path.resolve()), "bytes":len(selected), "sha256":hashlib.sha256(selected).hexdigest()})
            for stem, wav in outputs.items():
                self.assertEqual(report["models"][0][stem], quality.identity(wav))
            self.assertEqual(report["models"][0]["export_request_sha256"], result["export_request_sha256"])
            with path.open("ab") as stream:
                stream.write(b"\n")
            with self.assertRaisesRegex(ValueError, "worker result JSON exceeds 8 MiB"):
                compare_separation.compare(args)

    def test_separation_rejects_swapped_or_unidentified_stems(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            folder, audio, _ = self.music_corpus(root)
            outputs = {stem:str(folder / (stem + ".wav")) for stem in ("vocals", "accompaniment")}
            mixture = folder / "mixture.wav"
            path = folder / "result.json"
            args = SimpleNamespace(mixture=mixture, reference=folder / "vocals.wav", result=[path], provenance="test")
            report = {**export_evidence({"operation":"separate"}, outputs),
                      "source_sha256":quality.identity(mixture)["sha256"], "channels":2, "frames":len(audio), "sample_rate":8000}
            for hashes in (None, {}, {"vocals":"not a digest", "accompaniment":"0" * 64}):
                with self.subTest(hashes=hashes):
                    path.write_text(json.dumps(report | {"output_sha256":hashes}))
                    with self.assertRaisesRegex(ValueError, "exported WAV SHA256"):
                        compare_separation.compare(args)
            # An older report can name a same-shape WAV from a different export.
            for stem, other in (("vocals", "accompaniment"), ("accompaniment", "vocals")):
                with self.subTest(stem=stem):
                    path.write_text(json.dumps(report | {"outputs":outputs | {stem:outputs[other]}}))
                    with self.assertRaisesRegex(ValueError, "exported WAV identity mismatch: " + stem):
                        compare_separation.compare(args)

    def test_missing_or_different_worker_source_is_rejected_before_output_scoring(self):
        for source_hash in (None, "b"*64):
            with self.subTest(source_hash=source_hash), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                _, _, argv = self.music_corpus(root)
                with patch.object(sys, "argv", argv), patch.object(evaluate.subprocess, "run", side_effect=worker_with_source_hash(source_hash)):
                    with self.assertRaisesRegex(ValueError, "worker input does not match"):
                        evaluate.main()

    def test_music_scores_the_identity_bound_pair_and_backing(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            folder, audio, argv = self.music_corpus(root)
            manifest = root / "manifest.json"
            admitted_checksum = hashlib.sha256(manifest.read_bytes()).hexdigest()
            identities = {name:quality.identity(folder / (name + ".wav"))["sha256"]
                          for name in ("mixture", "vocals", "accompaniment")}
            def worker(command, **kwargs):
                request = json.loads(Path(command[-1]).read_text())
                destination = Path(request["output_dir"])
                destination.mkdir()
                outputs = {}
                for name, data in (("vocals", audio), ("accompaniment", audio * 0.5)):
                    path = destination / (name + ".wav")
                    sf.write(path, data, 8000, subtype="FLOAT")
                    outputs[name] = str(path)
                # Later reference changes must not relabel the snapshot already loaded.
                sf.write(folder / "vocals.wav", audio * 0.25, 8000, subtype="FLOAT")
                sf.write(folder / "accompaniment.wav", audio * 0.25, 8000, subtype="FLOAT")
                # A later edit must not relabel the admitted records.
                manifest.write_text("{}")
                result = {"source_sha256":identities["mixture"], **export_evidence(request, outputs),
                          "processing":{"core_seconds":24}, "metrics":{"real_time_factor":1.0}}
                (destination / "result.json").write_text(json.dumps(result))
                event = {"version":export.worker.EVENT_VERSION, "type":"complete", "task_id":request["task_id"]}
                return subprocess.CompletedProcess(command, 0, json.dumps(event) + "\n", "")
            with patch.object(sys, "argv", argv), patch.object(evaluate.subprocess, "run", side_effect=worker), patch("builtins.print"):
                evaluate.main()
            report = json.loads((root / "evaluation" / "report.json").read_text())
            run = report["runs"][0]
            self.assertEqual(run["corpus_manifest_sha256"], admitted_checksum)
            self.assertEqual(run["input_sha256"], identities["mixture"])
            self.assertEqual(run["reference_sha256"], identities["vocals"])
            self.assertEqual(run["accompaniment_reference_sha256"], identities["accompaniment"])
            self.assertEqual(run["output_quality"]["rms_error"], 0)
            self.assertEqual(run["accompaniment_quality"]["rms_error"], 0)
            for field in ("worker_subprocess_wall_seconds", "evaluation_wall_seconds"):
                self.assertGreaterEqual(run[field], 0)
                self.assertEqual(report["timing_summary"][field]["median"], run[field])
            json.dumps(report, allow_nan=False)


class PreparedQualityTests(unittest.TestCase):
    def test_channel_reuse_preserves_dense_metrics_across_blocks(self):
        time = np.arange(65536 + 31, dtype="float64")
        reference = np.sin(time / 17) + 0.125
        reference.flags.writeable = False
        original = reference.copy()
        prepared = quality.PreparedChannel(reference)
        for estimate in (reference, reference * 0.75 + np.cos(time / 7) * 0.03,
                         np.zeros_like(reference)):
            measured = quality.channel_metrics(prepared, estimate)
            error = estimate - reference
            self.assertAlmostEqual(measured["reference_rms"], np.sqrt(np.mean(reference**2)))
            self.assertEqual(measured["reference_dc"], float(reference.mean()))
            self.assertAlmostEqual(measured["estimate_rms"], np.sqrt(np.mean(estimate**2)))
            self.assertEqual(measured["peak_abs"], float(np.max(np.abs(estimate))))
            self.assertEqual(measured["peak_error_abs"], float(np.max(np.abs(error))))
            self.assertEqual(measured["overs_count"], int(np.count_nonzero(np.abs(estimate) > 1)))
            expected_snr = quality.db_ratio(float(np.dot(reference, reference)), float(np.dot(error, error)))
            if isinstance(expected_snr, float):
                self.assertAlmostEqual(measured["snr_db"], expected_snr, places=11)
            else:
                self.assertEqual(measured["snr_db"], expected_snr)
            self.assertEqual((measured["si_sdr_db"], measured["least_squares_reference_gain"]),
                             projection_metrics(reference, estimate))
        np.testing.assert_array_equal(reference, original)

    def test_snapshot_frame_policy_preserves_pcm_and_identity(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "input.wav"
            audio = np.arange(32, dtype="float32")[:, None] / 64
            sf.write(path, audio, 48000, subtype="FLOAT")
            for limit in (None, len(audio)):
                captured = quality.load_identified(path, dtype="float32", max_frames=limit)
                np.testing.assert_array_equal(captured.data, audio)
                self.assertEqual(captured.rate, 48000)
                self.assertEqual(captured.identity, quality.identity(path))
                self.assertFalse(captured.data.flags.writeable)
            with self.assertRaisesRegex(ValueError, "evaluation bound exceeded"):
                quality.load_identified(path, max_frames=len(audio) - 1)

    def test_case_snapshots_keep_identity_and_score_each_output_independently(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            reference = np.array([[-0.25], [0.25], [-0.125], [0.125]], dtype="float64")
            noisy = reference + np.array([[0.0625], [0.0625], [-0.0625], [-0.0625]])
            ref_path, noisy_path = root / "clean.wav", root / "noisy.wav"
            sf.write(ref_path, reference, 8000, subtype="FLOAT")
            sf.write(noisy_path, noisy, 8000, subtype="FLOAT")
            prepared = quality.ReferenceEvaluation(ref_path)
            baseline = prepared.baseline(noisy_path)
            reference_identity, noisy_identity = quality.identity(ref_path), quality.identity(noisy_path)
            sf.write(ref_path, reference * 0.5, 8000, subtype="FLOAT")
            sf.write(noisy_path, noisy * 0.5, 8000, subtype="FLOAT")
            for index, output in enumerate((reference, noisy, np.zeros_like(reference))):
                path = root / f"output-{index}.wav"
                sf.write(path, output, 8000, subtype="FLOAT")
                report = prepared.score(path, "test corpus", "test implementation", baseline=baseline)
                self.assertEqual(report["reference"], reference_identity)
                self.assertEqual(report["noisy_baseline"], noisy_identity)
                self.assertEqual(report["estimate"], quality.identity(path))
                self.assertEqual(report["metrics_by_channel"], [quality.channel_metrics(quality.PreparedChannel(reference[:, 0]), output[:, 0])])
                self.assertEqual(report["baseline_metrics_by_channel"], [quality.channel_metrics(quality.PreparedChannel(reference[:, 0]), noisy[:, 0])])
                json.dumps(report, allow_nan=False)
            fresh = quality.ReferenceEvaluation(ref_path)
            self.assertNotEqual(fresh.audio.identity, prepared.audio.identity)
            with self.assertRaisesRegex(ValueError, "another reference"):
                fresh.score(root / "output-0.wav", "test", "test", baseline=baseline)

    def test_standalone_api_preserves_reconstruction_and_exact_output_contract(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            reference = np.array([[-0.25, 0.25], [0.25, -0.25]], dtype="float64")
            for name, data in (("reference", reference), ("estimate", reference),
                               ("noisy", reference * 1.5), ("mixture", reference * 1.5),
                               ("complement", reference * 0.5)):
                sf.write(root / (name + ".wav"), data, 8000, subtype="FLOAT")
            args = SimpleNamespace(**{name:str(root / (name + ".wav")) for name in
                                   ("reference", "estimate", "noisy", "mixture", "complement")},
                                   provenance="test corpus", implementation="test implementation")
            report = quality.evaluate(args)
            self.assertEqual(report["reconstruction"]["residual_peak"], 0)
            self.assertEqual(report["metrics_by_channel"][0]["si_sdr_db"], "infinity")
            self.assertEqual(report["reconstruction"]["mixture"], quality.identity(args.mixture))
            for data, rate, message in ((reference[:1], 8000, "alignment"),
                                        (reference[:, :1], 8000, "alignment"),
                                        (reference, 16000, "alignment"),
                                        (reference * np.nan, 8000, "non-finite")):
                sf.write(args.estimate, data, rate, subtype="FLOAT")
                with self.subTest(shape=data.shape, rate=rate, message=message):
                    with self.assertRaisesRegex(ValueError, message):
                        quality.evaluate(args)

    def render_estimate(self, source, estimate, profile, mode, repeat, reference):
        input_audio, rate = sf.read(source, always_2d=True)
        if mode == "profile":
            profile_audio, profile_rate = sf.read(profile[0], always_2d=True)
            self.assertEqual(profile_rate, rate)
            np.testing.assert_array_equal(profile_audio, input_audio - reference[:, None])
        factor = {"stationary":1.0, "profile":0.75, "adaptive":0.5}[mode] - repeat * 0.125
        sf.write(estimate, input_audio * factor, rate, subtype="FLOAT")

    def test_classical_modes_share_the_pair_and_score_each_final_output(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            corpus = root / "speech-00"
            corpus.mkdir()
            binary = root / "renderer"
            binary.write_bytes(b"test renderer identity")
            reference = np.array([-0.25, 0.25, -0.125, 0.125], dtype="float64")
            noisy = reference + np.array([0.0625, 0.0625, -0.0625, -0.0625])
            ref_path, noisy_path = corpus / "clean.wav", corpus / "white_+0dB.wav"
            sf.write(ref_path, reference, 8000, subtype="FLOAT")
            sf.write(noisy_path, noisy, 8000, subtype="FLOAT")
            (corpus / "manifest.json").write_text(json.dumps({"schema":2,
                "reference":{"path":ref_path.name, "name":"clean", "snr_db":None,
                             "sha256":quality.identity(ref_path)["sha256"]},
                "provenance":"test corpus", "shared_reference_rms":0.08,
                "cases":[{"path":noisy_path.name, "name":"white_+0dB", "snr_db":0,
                          "sha256":quality.identity(noisy_path)["sha256"]}]}))
            def render(command, **kwargs):
                _, source, estimate, config_path, *profile = command
                config = json.loads(Path(config_path).read_text())
                repeat = int(Path(estimate).stem.rsplit("-", 1)[1])
                self.render_estimate(source, estimate, profile, config["mode"], repeat, reference)
                if Path(source) == noisy_path:
                    # Scoring and the oracle profile must use the same loaded reference,
                    # not a later file version with a newly attached identity.
                    sf.write(ref_path, reference * 0.5, 8000, subtype="FLOAT")
                return subprocess.CompletedProcess(command, 0, json.dumps({"core_seconds":repeat + 1}), "")
            argv = ["run_classical.py", "--binary", str(binary), "--corpus", str(corpus),
                    "--output", str(root / "results"), "--repeats", "2"]
            with patch.object(sys, "argv", argv), patch.object(run_classical.subprocess, "run", side_effect=render), patch("builtins.print"):
                run_classical.main()
            report = json.loads((root / "results" / "report.json").read_text())
            self.assertEqual(len(report["reports"]), 6)
            for row in report["reports"]:
                baseline = reference if row["noise_kind"] == "clean" else noisy
                self.assertEqual(row["timings"], [{"core_seconds":1}, {"core_seconds":2}])
                output, _ = sf.read(row["estimate"]["path"])
                self.assertEqual(row["metrics_by_channel"], [quality.channel_metrics(quality.PreparedChannel(reference), output)])
                self.assertEqual(row["baseline_metrics_by_channel"], [quality.channel_metrics(quality.PreparedChannel(reference), baseline)])
                self.assertEqual(row["estimate"], quality.identity(row["estimate"]["path"]))
            json.dumps(report, allow_nan=False)

    def test_classical_same_named_corpora_and_case_stems_keep_all_outputs(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            binary = root / "renderer"
            binary.write_bytes(b"test renderer identity")
            argv = ["run_classical.py", "--binary", str(binary),
                    "--output", str(root / "results"), "--repeats", "2"]
            expected = {}
            reference_by_source = {}
            for corpus_index in range(2):
                corpus = root / str(corpus_index) / "same-corpus"
                corpus.mkdir(parents=True)
                reference = np.array([-0.25, 0.25, -0.125, 0.125]) / (corpus_index + 1)
                reference_path = corpus / "clean.wav"
                sf.write(reference_path, reference, 8000, subtype="FLOAT")
                cases = []
                for case_index in range(2):
                    source = corpus / str(case_index) / "same-stem.wav"
                    source.parent.mkdir()
                    noisy = reference + (case_index + 1) * np.array([0.03125, 0.03125, -0.03125, -0.03125])
                    sf.write(source, noisy, 8000, subtype="FLOAT")
                    cases.append({"path":str(source), "name":f"noise-{case_index}", "snr_db":0})
                (corpus / "manifest.json").write_text(json.dumps({"schema":2,
                    "reference":{"path":reference_path.name, "name":"clean", "snr_db":None,
                                 "sha256":quality.identity(reference_path)["sha256"]},
                    "provenance":"test corpus", "shared_reference_rms":0.08,
                    "cases":[{**case, "path":str(Path(case["path"]).relative_to(corpus)),
                              "sha256":quality.identity(case["path"])["sha256"]} for case in cases]}))
                for case in [{"path":str(reference_path), "name":"clean"}, *cases]:
                    source = Path(case["path"])
                    reference_by_source[str(source)] = reference
                    for mode in ("stationary", "profile", "adaptive"):
                        expected[(str(reference_path), case["name"], mode)] = quality.identity(source)
                argv.extend(["--corpus", str(corpus)])
            outputs = {}
            configs = set()
            profiles = set()
            repeats = {}
            def render(command, **kwargs):
                _, source, estimate, config_path, *profile = command
                config = json.loads(Path(config_path).read_text())
                key = (source, config["mode"])
                repeat = repeats.get(key, 0)
                repeats[key] = repeat + 1
                if repeat == 0:
                    self.assertNotIn(config_path, configs)
                    configs.add(config_path)
                    if profile:
                        self.assertNotIn(profile[0], profiles)
                        profiles.add(profile[0])
                self.assertFalse(Path(estimate).exists())
                self.render_estimate(source, estimate, profile, config["mode"], repeat, reference_by_source[source])
                outputs[estimate] = quality.identity(estimate)
                return subprocess.CompletedProcess(command, 0, json.dumps({"core_seconds":repeat + 1}), "")
            with patch.object(sys, "argv", argv), patch.object(run_classical.subprocess, "run", side_effect=render), patch("builtins.print"):
                run_classical.main()
            report = json.loads((root / "results" / "report.json").read_text())
            self.assertEqual(len(report["reports"]), len(expected))
            self.assertEqual(len(outputs), len(expected) * 2)
            self.assertEqual(len(configs), len(expected))
            self.assertEqual(len(profiles), 6)
            self.assertEqual(set(repeats.values()), {2})
            self.assertEqual({mode:summary["cases"] for mode, summary in report["summary"].items()},
                             {"stationary":4, "profile":4, "adaptive":4})
            seen = set()
            for row in report["reports"]:
                key = (row["reference"]["path"], row["noise_kind"], row["mode"])
                self.assertNotIn(key, seen)
                seen.add(key)
                self.assertEqual(row["noisy_baseline"], expected[key])
                self.assertEqual(row["reference"], quality.identity(key[0]))
                self.assertEqual(row["estimate"], outputs[row["estimate"]["path"]])
                baseline, rate = sf.read(row["noisy_baseline"]["path"])
                estimate, estimate_rate = sf.read(row["estimate"]["path"])
                self.assertEqual(estimate_rate, rate)
                factor = {"stationary":1.0, "profile":0.75, "adaptive":0.5}[row["mode"]] - 0.125
                np.testing.assert_array_equal(estimate, baseline * factor)
            self.assertEqual(seen, set(expected))
            for path, identity in outputs.items():
                self.assertEqual(quality.identity(path), identity)


class BenchmarkRepeatTests(unittest.TestCase):
    def test_export_report_requires_matching_successful_completion(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            request = {"task_id": "expected", "output_dir": str(root)}
            report = {"source_sha256": "a" * 64}
            (root / "result.json").write_text(json.dumps(report))
            event = {"version": export.worker.EVENT_VERSION, "type": "complete", "task_id": "expected"}
            for event_changes, status in (({"task_id": "other"}, 0), ({"version": 0}, 0),
                                          ({"type": "progress"}, 0), ({}, 1)):
                with self.subTest(event_changes=event_changes, status=status):
                    completed = subprocess.CompletedProcess([], status, json.dumps(event | event_changes), "")
                    with self.assertRaises(RuntimeError):
                        export.completed_export_report(completed, request, report["source_sha256"])

    def test_completed_event_and_source_cannot_admit_another_requests_report(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            request = {"task_id":"same", "operation":"speech", "output_dir":str(root), "threads":1}
            event = {"version":export.worker.EVENT_VERSION, "type":"complete", "task_id":"same"}
            completed = subprocess.CompletedProcess([], 0, json.dumps(event), "")
            report = {"source_sha256":"a" * 64, "outputs":{"speech":str(root / "speech.wav")},
                      "output_sha256":{"speech":"b" * 64}}
            for fields in ({}, {"export_request_sha256":export.common.canonical_digest(request | {"threads":2})}):
                with self.subTest(fields=fields):
                    (root / "result.json").write_text(json.dumps(report | fields))
                    with self.assertRaisesRegex(ValueError, "export request"):
                        export.completed_export_report(completed, request, report["source_sha256"])
            wrong_directory = {"speech":str(root.parent / "previous-run" / "speech.wav")}
            (root / "result.json").write_text(json.dumps(report | {"outputs":wrong_directory,
                "export_request_sha256":export.common.canonical_digest(request)}))
            with self.assertRaisesRegex(ValueError, "submitted export directory"):
                export.completed_export_report(completed, request, report["source_sha256"])

    def benchmark_inputs(self, root):
        audio = np.array([[-0.25], [0.25], [-0.125], [0.125]], dtype="float32")
        paths = {name:root / (name + ".wav") for name in ("reference", "input", "upstream", "backing")}
        for path in paths.values():
            sf.write(path, audio, 8000, subtype="FLOAT")
        manifest = root / "manifest.json"
        manifest.write_text("{}")
        request_path = root / "request.json"
        request_path.write_text(json.dumps({"output_dir":str(root / "worker"), "input_path":str(paths["input"]),
                                            "operation":"separate", "task_id":"identity"}))
        argv = ["benchmark.py", "--request", str(request_path), "--reference", str(paths["reference"]),
                "--upstream-reference", str(paths["upstream"]), "--accompaniment-reference", str(paths["backing"]),
                "--corpus-manifest", str(manifest), "--report", str(root / "report.json")]
        return paths, argv

    def test_changed_fixed_input_reference_upstream_or_backing_is_not_scored(self):
        for name in ("reference", "input", "upstream", "backing"):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                paths, argv = self.benchmark_inputs(root)
                with patch.object(sys, "argv", argv), replace_after_decode(paths[name], in_place=True):
                    with self.assertRaisesRegex(ValueError, "audio changed while loading"):
                        benchmark.main()
                self.assertFalse((root / "worker-request-0.json").exists())

    def test_missing_or_changed_worker_input_hash_is_rejected_before_scoring(self):
        for source_hash in (None, "b"*64):
            with self.subTest(source_hash=source_hash), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                _, argv = self.benchmark_inputs(root)
                with patch.object(sys, "argv", argv), patch.object(benchmark.subprocess, "run", side_effect=worker_with_source_hash(source_hash)):
                    with self.assertRaisesRegex(ValueError, "worker input does not match"):
                        benchmark.main()

    def test_each_repeat_scores_its_own_output_against_fixed_inputs(self):
        import soundfile as sf
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            rate = 8000
            reference = np.sin(np.arange(512, dtype="float32")[:, None] * 0.125) * 0.25
            noisy = reference * 0.5
            reference_path, input_path = root/"reference.wav", root/"input.wav"
            sf.write(reference_path, reference, rate, subtype="FLOAT")
            sf.write(input_path, noisy, rate, subtype="FLOAT")
            manifest = root/"manifest.json"
            manifest.write_text("{}")
            request = {"output_dir":str(root/"worker"), "input_path":str(input_path),
                       "operation":"speech", "task_id":"repeat"}
            request_path = root/"request.json"
            request_path.write_text(json.dumps(request))
            requests = []
            outputs = [reference, reference*0.75, np.zeros_like(reference)]
            def worker(command, **kwargs):
                current = json.loads(Path(command[-1]).read_text())
                destination = Path(current["output_dir"])
                destination.mkdir()
                output_path = destination/"speech.wav"
                sf.write(output_path, outputs[len(requests)], rate, subtype="FLOAT")
                requests.append(current)
                result = {**export_evidence(current, {"speech":str(output_path)}), "processing":{"core_seconds":24},
                          "source_sha256":hashlib.sha256(input_path.read_bytes()).hexdigest()}
                (destination/"result.json").write_text(json.dumps(result))
                event = {"version":export.worker.EVENT_VERSION, "type":"complete", "task_id":"repeat"}
                return subprocess.CompletedProcess(command, 0, json.dumps(event)+"\n", "")
            report_path = root/"report.json"
            argv = ["benchmark.py", "--request", str(request_path), "--reference", str(reference_path),
                    "--corpus-manifest", str(manifest), "--repeats", "3", "--report", str(report_path)]
            with patch.object(sys, "argv", argv), patch.object(benchmark.subprocess, "run", side_effect=worker), \
                    patch("builtins.print"):
                benchmark.main()
            report = json.loads(report_path.read_text())
            prepared = benchmark.PreparedReference(reference, rate)
            self.assertEqual(report["input_quality"], prepared.score(noisy))
            self.assertEqual(len({current["output_dir"] for current in requests}), 3)
            for current in requests:
                self.assertEqual({key:value for key,value in current.items() if key != "output_dir"},
                                 {key:value for key,value in request.items() if key != "output_dir"})
            for run, output in zip(report["runs"], outputs):
                self.assertEqual(run["reference_quality"], prepared.score(output))
            self.assertEqual(report["runs"][0]["reference_quality"]["rms_error"], 0)
            self.assertGreater(report["runs"][1]["reference_quality"]["rms_error"], 0)
            self.assertGreater(report["runs"][2]["reference_quality"]["rms_error"],
                               report["runs"][1]["reference_quality"]["rms_error"])


if __name__ == "__main__":
    unittest.main()
