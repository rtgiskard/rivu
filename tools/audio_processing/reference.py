#!/usr/bin/env python3
"""Create an independent upstream inference reference.

Use the same interpreter/model manifest as worker.py. Example:
  python tools/audio_processing/reference.py --model-manifest /abs/manifest.json \
    --input /abs/input.wav --output /abs/reference.wav --threads 4

Kim calls public upstream unblend Separator on the complete input (max40s), not
worker chunking. Moss executes the pinned original decode and helper functions,
not our decoder. Inputs are resampled in explicit training units, then returned
to source rate/length. No peak normalization or output clipping is applied.
The MossFormer2 reference fetches its pinned scripts on demand.
"""
import argparse
import ast
from contextlib import ExitStack, redirect_stdout
from hashlib import sha256
import json
import math
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
from types import SimpleNamespace

if __package__:
    from .export import FileInput
    from .common import read_validated_manifest_with_digest, check_packages, digest
    from .models import CODE_BASE, download
    from .runtime.worker import deny_network
else:
    from export import FileInput
    from common import read_validated_manifest_with_digest, check_packages, digest
    from models import CODE_BASE, download
    from runtime.worker import deny_network


def load_source(path):
    with ExitStack() as stack:
        source = FileInput(path, stack)
        info = source.reader
        if (info.format not in ("WAV", "WAVEX", "RF64") or info.subtype != "FLOAT"
                or info.channels not in (1, 2) or not 0 < info.frames <= 40*info.samplerate):
            raise ValueError("reference requires nonempty float32 mono/stereo WAV <=40seconds")
        source.admit()
        audio = source.window(0, info.frames)
        source_sha256 = source.finish()
        if audio.shape != (info.frames, info.channels):
            raise ValueError("reference input changed shape while loading")
        return audio, info.samplerate, source_sha256


MOSS_REFERENCE_HASHES = {
    "misc.py": "c8b81a12efd673dd3ead2dd8ca9e09e6be0575482e3a2f2ff0b9a4dc0122ca1b",
    "decode.py": "e19417ea6b0556af8b002a2260d9ec287ed4d776eb49e9612586f217ee13f6be",
}


def moss_reference_sources():
    with TemporaryDirectory() as scratch:
        sources = {}
        for name, expected in MOSS_REFERENCE_HASHES.items():
            path = Path(scratch) / name
            download(CODE_BASE + "clearvoice/clearvoice/utils/" + name, path, 1024**2)
            source = path.read_bytes()
            if sha256(source).hexdigest() != expected:
                raise ValueError("MossFormer2 reference source SHA256 mismatch: " + name)
            sources[name] = source
    return sources


def upstream_moss(base, audio, device, sources):
    import numpy as np
    import torch
    import torchaudio
    from runtime.mossformer import load_model
    namespace = {"np":np,"torch":torch,"torchaudio":torchaudio,"MAX_WAV_VALUE":32768.0}
    helpers = ast.parse(sources["misc.py"])
    decoder = ast.parse(sources["decode.py"])
    for tree,names in ((helpers,{"compute_fbank","stft","istft"}),
                       (decoder,{"decode_one_audio_mossformer2_se_48k"})):
        functions = [node for node in tree.body if isinstance(node,ast.FunctionDef) and node.name in names]
        if len(functions) != len(names):
            raise ValueError("pinned upstream reference function set is incomplete")
        exec(compile(ast.Module(body=functions,type_ignores=[]),"pinned-upstream-reference","exec"),namespace)
    model = load_model(base,device)
    args = SimpleNamespace(sampling_rate=48000,win_len=1920,win_inc=384,fft_len=1920,
                           num_mels=60,win_type="hamming",one_time_decode_length=100,decode_window=4)
    outputs=[]
    for channel in range(audio.shape[1]):
        torch.manual_seed(0)
        count = len(audio)
        padded_length = max(1920,math.ceil(max(0,count-1920)/384)*384+1920)
        padded = np.pad(audio[:,channel],(0,padded_length-count))
        with torch.inference_mode():
            result=namespace["decode_one_audio_mossformer2_se_48k"](model,device,padded[None,:],args)
        outputs.append(np.asarray(result).reshape(-1)[:count])
    return np.stack(outputs,axis=1)


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--model-manifest",type=Path,required=True)
    parser.add_argument("--input",type=Path,required=True)
    parser.add_argument("--output",type=Path,required=True)
    parser.add_argument("--threads",type=int,default=4)
    parser.add_argument("--device",choices=("cpu","cuda"),default="cpu")
    parser.add_argument("--overlap",type=float,default=0.75)
    args=parser.parse_args()
    if args.output.exists() or not 1<=args.threads<=8 or not 0<=args.overlap<=0.875:
        parser.error("output must not exist; threads1..8; overlap0..0.875")
    manifest, manifest_sha256 = read_validated_manifest_with_digest(args.model_manifest)
    check_packages(manifest)
    base = args.model_manifest.resolve().parent
    if manifest["id"] == "MossFormer2_SE_48K":
        sources = moss_reference_sources()
    for key in ("OMP_NUM_THREADS","MKL_NUM_THREADS","OPENBLAS_NUM_THREADS"):
        os.environ[key]=str(args.threads)
    deny_network()
    import numpy as np
    import soundfile as sf
    import torch
    from scipy.signal import resample_poly
    audio,rate,source_sha256=load_source(args.input)
    model_rate=44100 if manifest["operation"]=="separate" else 48000
    divisor=math.gcd(rate,model_rate)
    model_audio=resample_poly(audio,model_rate//divisor,rate//divisor,axis=0).astype("float32") if rate!=model_rate else audio
    torch.set_num_threads(args.threads)
    torch.set_num_interop_threads(1)
    torch.manual_seed(0)
    torch.backends.cuda.matmul.allow_tf32=False
    torch.backends.cudnn.allow_tf32=False
    with redirect_stdout(sys.stderr):
        if manifest["id"]=="MossFormer2_SE_48K":
            result=upstream_moss(base,model_audio,args.device,sources)
        elif manifest["id"]=="melband_roformer_kim":
            from unblend import Separator
            from unblend.repo import ModelRepository

            repository = ModelRepository(metadata_path=base / "registry.json", extra_models=[])
            model = repository.get_model(manifest["id"])
            separator=Separator(model,device=args.device,dtype=torch.float32,compile=False,chunk_batch_size=1,custom_kernels=False)
            with torch.inference_mode():
                result=separator.separate((torch.from_numpy(np.ascontiguousarray(model_audio.T)),44100),shifts=0,
                    split_overlap=args.overlap,seed=0).sources["vocals"].detach().cpu().numpy().T
        else:
            parser.error("independent reference is implemented for MossFormer2 and Kim, not other models")
    if rate!=model_rate:
        result=resample_poly(result,rate//divisor,model_rate//divisor,axis=0).astype("float32")
    result=result[:len(audio)]
    if result.shape!=audio.shape or not np.isfinite(result).all():
        raise ValueError("reference changed shape or produced nonfinite audio")
    with args.output.open("xb") as output:
        sf.write(output,result,rate,format="WAV",subtype="FLOAT")
    print(json.dumps({"output":str(args.output.resolve()),"sha256":digest(args.output),"source_sha256":source_sha256,
                      "manifest_sha256":manifest_sha256,"command":sys.argv,"frames":len(result),"rate":rate}))

if __name__=="__main__":
    main()
