# Local model adapter. Rust feeds mono 16 kHz little-endian float32 on stdin.
import sys

import numpy as np
from faster_whisper import WhisperModel

model_name, language = sys.argv[1:]
audio = np.frombuffer(sys.stdin.buffer.read(), dtype="<f4")
model = WhisperModel(model_name, device="cpu", compute_type="int8", cpu_threads=2)
segments, _info = model.transcribe(
    audio,
    language=language or None,
    vad_filter=True,
    beam_size=1,
    # 繁體提示：whisper 的中文預設常出簡體。
    initial_prompt="以下是繁體中文的口語句子。",
)
print("".join(s.text for s in segments).strip())
