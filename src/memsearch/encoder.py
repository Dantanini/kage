"""Embedded offline worker. Input is one query and two maps of eligible ids.
Only scores and fixed error codes cross back. No query or passage cache.
"""
import json
from pathlib import Path
import sys

MODEL = "google/embeddinggemma-300m"
PLAIN = "gemma300-plain-c400"
EXTRA = "gemma300-enr-doc"
DIM = 768


def rows(folder, variant, eligible, question, works):
    import numpy as np

    found = {}
    bad = False
    if not eligible:
        return found, bad
    for path in sorted(folder.glob(variant + "-*.json")):
        try:
            matrix = path.with_suffix(".npy")
            if (path.resolve() != path or matrix.resolve() != matrix
                    or not path.is_file() or not matrix.is_file()
                    or path.stat().st_size > 2_000_000):
                raise ValueError()
            m = json.loads(path.read_bytes())
            keys = m["h"]
            n = len(keys)
            if (m["model"] != MODEL or m["variant"] != variant
                    or m.get("scope") != ("works" if works else None)
                    or not isinstance(keys, list) or not 0 < n <= 16384
                    or m["n"] != n or m["dim"] != DIM
                    or (variant == EXTRA and len(m["eh"]) != n)):
                raise ValueError()
            # Filter each position before loading or comparing any vector.
            valid = [i for i, h in enumerate(keys) if h in eligible and
                     (variant != EXTRA or (eligible[h] and eligible[h] == m["eh"][i]))]
            if not valid:
                continue
            arr = np.load(matrix, mmap_mode="r", allow_pickle=False)
            if arr.shape != (n, DIM) or arr.dtype != np.dtype("<f2"):
                raise ValueError()
            stamp = str(m.get("at", ""))
            for begin in range(0, len(valid), 512):
                pos = valid[begin:begin+512]
                block = arr[pos].astype(np.float32)
                norms = np.linalg.norm(block, axis=1)
                sims = block @ question
                for i, norm, value in zip(pos, norms, sims):
                    if not 0.98 < norm < 1.02:
                        bad = True
                        continue
                    h = keys[i]
                    if h not in found or stamp >= found[h][0]:
                        found[h] = stamp, float(value)
        except (OSError, ValueError, KeyError, TypeError, IndexError, EOFError):
            bad = True
    return found, bad


def search(job, question):
    root = Path(job["dir"])
    memory, works = job["memory"], job["works"]
    plain, bad = rows(root / "vec", PLAIN, memory, question, False)
    extra, stale = rows(root / "vec", EXTRA, memory, question, False)
    novels, broken = rows(root / "works" / "vec", PLAIN, works, question, True)
    partial = bad or stale or broken
    if not plain and not novels:
        return dict(error="invalid_vectors" if partial else "no_vectors")

    def top(base, aug):
        # Half the sum is on the same scale as the plain cosine when
        # enrichment is missing. Rank order equals plain + (extra or plain).
        scores = ((h, (v[1] + aug.get(h, v)[1]) * 0.5) for h, v in base.items())
        return sorted(scores, key=lambda item: -item[1])[:30]

    return dict(memory=top(plain, extra), works=top(novels, {}),
                scored=len(plain) + len(novels), paired=len(plain.keys() & extra.keys()),
                partial=partial)


def main():
    try:
        import numpy as np
        from fastembed import TextEmbedding
        model = TextEmbedding(MODEL, cache_dir=sys.argv[1], threads=2, local_files_only=True)
    except Exception:
        print('{"error":"model_missing"}', flush=True)
        return
    for line in sys.stdin.buffer:
        try:
            job = json.loads(line)
            text = "task: search result | query: " + job["question"][:1024]
            q = next(iter(model.embed([text]))).astype(np.float32)
            length = np.linalg.norm(q)
            if q.shape != (DIM,) or not np.isfinite(length) or length <= 0:
                raise ValueError()
            result = search(job, q / length)
            print(json.dumps(result, allow_nan=False), flush=True)
            del job, text, line
        except Exception:
            print('{"error":"encoder_failed"}', flush=True)
            return


if __name__ == "__main__":
    main()
