"""Model boundary without downloads, real inference or a live microphone."""
from io import BytesIO
from pathlib import Path
import runpy
import struct
import sys
from types import SimpleNamespace

import pytest


@pytest.mark.parametrize("language", ["zh", ""])
def test_stt_model_consumes_the_stream_without_changing_inference(monkeypatch, capsys, language):
    adapter = Path(__file__).parents[1] / "src/bot/voice_stt.py"
    audio = struct.pack("<3f", -1.0, 0.0, 0.5)
    seen = []

    def read(raw, dtype):
        assert raw == audio and dtype == "<f4"
        return struct.unpack("<3f", raw)

    class Model:
        def __init__(self, name, **kw):
            assert name == "local-model"
            assert kw == dict(device="cpu", compute_type="int8", cpu_threads=2)

        def transcribe(self, samples, **kw):
            assert samples == (-1, 0, 0.5)
            assert kw == dict(language=language or None, vad_filter=True, beam_size=1,
                              initial_prompt="以下是繁體中文的口語句子。")
            seen.append(samples)
            return [SimpleNamespace(text=" 測"), SimpleNamespace(text="試 ")], None

    monkeypatch.setitem(sys.modules, "numpy", SimpleNamespace(frombuffer=read))
    monkeypatch.setitem(sys.modules, "faster_whisper", SimpleNamespace(WhisperModel=Model))
    monkeypatch.setattr(sys, "argv", ["-c", "local-model", language])
    monkeypatch.setattr(sys, "stdin", SimpleNamespace(buffer=BytesIO(audio)))
    runpy.run_path(str(adapter))
    assert len(seen) == 1
    assert capsys.readouterr().out == "測試\n"
