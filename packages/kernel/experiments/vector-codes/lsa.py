"""E533: vectors from real text without a model: LSA (TF-IDF reduced by a
randomized SVD) of E530's READMEs and their queries, for
`examples/vector_codes.rs`. Not a neural embedder; real text's vectors
all lean one way and spread unevenly over their dimensions, as an
embedder's do, which is what matters to codes of a bit a dimension.

    python3 -I lsa.py READMES_DIR OUT_DIR [DIMS]

READMES_DIR is `experiments/bm25-pruning/readmes.py`'s output (docs.tsv:
`key<TAB>text`, newlines as U+001E; queries.tsv: the query text in its
fifth field). DIMS is a comma list (default 256,384). Writes
OUT_DIR/D/docs.f32 and queries.f32 (unit f32 vectors, little-endian, in
the files' order; a text with no indexed term is left out) and info.json.
numpy only; nothing is downloaded.
"""
import json, os, re, sys

import numpy as np

VOCAB, OVERSAMPLE, POWER, SEED = 20000, 16, 2, 533
WORD = re.compile(r"[a-z0-9]+")


def words(t):
    return WORD.findall(t.replace("\x1e", "\n").lower())


def main():
    src, out = sys.argv[1], sys.argv[2]
    dims = [int(d) for d in (sys.argv[3] if len(sys.argv) > 3 else "256,384").split(",")]
    docs = []
    with open(os.path.join(src, "docs.tsv"), encoding="utf-8") as f:
        for line in f:
            docs.append(words(line.rstrip("\n").split("\t", 1)[1]))
    queries = []
    with open(os.path.join(src, "queries.tsv"), encoding="utf-8") as f:
        for line in f:
            queries.append(words(line.rstrip("\n").split("\t", 4)[4]))
    df = {}
    for d in docs:
        for w in set(d):
            df[w] = df.get(w, 0) + 1
    vocab = sorted((w for w, n in df.items() if n >= 2), key=lambda w: (-df[w], w))[:VOCAB]
    index = {w: i for i, w in enumerate(vocab)}
    idf = np.array([np.log(len(docs) / df[w]) + 1.0 for w in vocab], dtype=np.float32)

    def tfidf(texts):
        m = np.zeros((len(texts), len(vocab)), dtype=np.float32)
        for r, t in enumerate(texts):
            for w in t:
                i = index.get(w)
                if i is not None:
                    m[r, i] += 1.0
        np.log1p(m, out=m)
        m *= idf
        n = np.linalg.norm(m, axis=1)
        keep = n > 0
        return m[keep] / n[keep, None], keep

    a, dkeep = tfidf(docs)
    q, qkeep = tfidf(queries)
    k = max(dims)
    rng = np.random.default_rng(SEED)
    y = a @ rng.standard_normal((a.shape[1], k + OVERSAMPLE), dtype=np.float32)
    for _ in range(POWER):
        y, _ = np.linalg.qr(y)
        y = a @ (a.T @ y)
    basis, _ = np.linalg.qr(y)
    _, s, vt = np.linalg.svd(basis.T @ a, full_matrices=False)
    info = {"docs": int(dkeep.sum()), "queries": int(qkeep.sum()), "vocab": len(vocab),
            "dropped_docs": int((~dkeep).sum()), "dropped_queries": int((~qkeep).sum())}
    for d in dims:
        comp = vt[:d].T
        os.makedirs(os.path.join(out, str(d)), exist_ok=True)
        for name, m in (("docs", a), ("queries", q)):
            v = m @ comp
            v /= np.maximum(np.linalg.norm(v, axis=1, keepdims=True), 1e-12)
            v.astype("<f4").tofile(os.path.join(out, str(d), name + ".f32"))
        mean = (a @ comp)
        mean /= np.linalg.norm(mean, axis=1, keepdims=True)
        info[f"mean_cos_{d}"] = float(np.linalg.norm(mean.mean(axis=0)))
    with open(os.path.join(out, "info.json"), "w") as f:
        json.dump(info, f)
    print(json.dumps(info))


if __name__ == "__main__":
    main()
