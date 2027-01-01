"""Offline vector format contract. Optional runtime packages stay optional."""
import importlib.util
import json
from pathlib import Path

import pytest

np = pytest.importorskip("numpy")
spec = importlib.util.spec_from_file_location("encoder", Path(__file__).resolve().parents[1] / "src/memsearch/encoder.py")
encoder = importlib.util.module_from_spec(spec)
spec.loader.exec_module(encoder)


def put(folder, variant, seq, keys, cosines, **fields):
    folder.mkdir(parents=True, exist_ok=True)
    path = folder / f"{variant}-{seq:06d}"
    meta = dict(model=encoder.MODEL, variant=variant, n=len(keys), dim=768, h=keys, **fields)
    path.with_suffix(".json").write_text(json.dumps(meta))
    matrix = np.zeros((len(keys), 768), dtype=np.float16)
    matrix[:, 0] = cosines
    matrix[:, 1] = np.sqrt(1 - np.square(cosines))
    np.save(path.with_suffix(".npy"), matrix)


def test_newest_matching_row_and_enrichment_fingerprint(tmp_path):
    d = tmp_path / "vec"
    put(d, encoder.PLAIN, 1, ["a", "b", "gone"], [.1, .75, 1], at="2031-01-01")
    put(d, encoder.PLAIN, 2, ["a"], [.6], at="2031-02-01")
    put(d, encoder.PLAIN, 3, ["a"], [.1], at="2031-01-02")
    put(d, encoder.EXTRA, 1, ["a", "b"], [1, .1], eh=["current", "stale"])
    job = dict(dir=str(tmp_path), memory={"a": "current", "b": "changed"}, works={})
    r = encoder.search(job, np.eye(1, 768, dtype=np.float32)[0])
    assert (r["scored"], r["paired"], r["partial"]) == (2, 1, False)
    assert [h for h, _ in r["memory"]] == ["a", "b"]
    assert dict(r["memory"]) == pytest.approx({"a": .8, "b": .75}, abs=.001)


def test_works_require_separate_folder_and_scope_and_valid_shape(tmp_path):
    d = tmp_path / "works/vec"
    put(tmp_path / "vec", encoder.PLAIN, 1, ["a"], [1])
    put(d, encoder.PLAIN, 1, ["a"], [1])
    job = dict(dir=str(tmp_path), memory={}, works={"a": None})
    q = np.eye(1, 768, dtype=np.float32)[0]
    assert encoder.search(job, q) == {"error": "invalid_vectors"}
    put(d, encoder.PLAIN, 2, ["a"], [.7], scope="works")
    r = encoder.search(job, q)
    assert r["partial"] and not r["memory"] and r["works"][0][1] == pytest.approx(.7, abs=.001)
    np.save(d / f"{encoder.PLAIN}-000002.npy", np.zeros((1, 123), dtype=np.float16))
    assert encoder.search(job, q) == {"error": "invalid_vectors"}
