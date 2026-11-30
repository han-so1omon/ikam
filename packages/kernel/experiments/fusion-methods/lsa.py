"""E535: LSA vectors (TF-IDF reduced by a randomized SVD, as E533's
`experiments/vector-codes/lsa.py`) for `pypi.py`'s READMEs and queries,
at several widths, so `examples/fusion_methods.rs` can fuse BM25 with
vectors of more than one strength. Not a neural embedder.

    python3 -I lsa.py DIR [DIMS]

Reads DIR/docs.tsv and DIR/queries.tsv (the query text in the fifth
field) and writes DIR/lsa-D/docs.f32 and queries.f32 for each D in DIMS
(a comma list, default 64,384): unit f32 vectors, little-endian, one a
line of the files, in their order. A text with no indexed term gets a
zero vector, so the files stay aligned. numpy only; nothing is
downloaded.
"""
import json, os, re, sys

import numpy as np

VOCAB, OVERSAMPLE, POWER, SEED = 20000, 16, 2, 535
WORD = re.compile(r"[a-z0-9]+")


def words(t):
    return WORD.findall(t.replace("\x1e", "\n").lower())


def main():
    src = sys.argv[1]
    dims = [int(d) for d in (sys.argv[2] if len(sys.argv) > 2 else "64,384").split(",")]
    with open(os.path.join(src, "docs.tsv"), encoding="utf-8") as f:
        docs = [words(l.rstrip("\n").split("\t", 1)[1]) for l in f]
    with open(os.path.join(src, "queries.tsv"), encoding="utf-8") as f:
        queries = [words(l.rstrip("\n").split("\t", 4)[4]) for l in f]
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
        return m / np.maximum(n, 1e-12)[:, None], int((n == 0).sum())

    a, dz = tfidf(docs)
    q, qz = tfidf(queries)
    k = max(dims)
    rng = np.random.default_rng(SEED)
    y = a @ rng.standard_normal((a.shape[1], k + OVERSAMPLE), dtype=np.float32)
    for _ in range(POWER):
        y, _ = np.linalg.qr(y)
        y = a @ (a.T @ y)
    basis, _ = np.linalg.qr(y)
    _, _, vt = np.linalg.svd(basis.T @ a, full_matrices=False)
    info = {"docs": len(docs), "queries": len(queries), "vocab": len(vocab),
            "empty_docs": dz, "empty_queries": qz}
    for d in dims:
        comp = vt[:d].T
        os.makedirs(os.path.join(src, f"lsa-{d}"), exist_ok=True)
        for name, m in (("docs", a), ("queries", q)):
            v = m @ comp
            v /= np.maximum(np.linalg.norm(v, axis=1, keepdims=True), 1e-12)
            v.astype("<f4").tofile(os.path.join(src, f"lsa-{d}", name + ".f32"))
    with open(os.path.join(src, "lsa.json"), "w") as f:
        json.dump(info, f)
    print(json.dumps(info))


if __name__ == "__main__":
    main()
