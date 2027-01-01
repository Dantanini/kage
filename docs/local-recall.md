# Offline search and automatic recall

A routed member turn runs the repository search once before dispatch. Retries reuse its evidence. A denial, an isolated topic, a command, an empty caption or a broadcast does not start a search. A failed search still allows an answer. Each audit event with kind `memory_recall` reports elapsed milliseconds, retrieval mode, eligible vectors compared, paired vectors and numbers of excerpts. It contains no question or passage.

## Operator settings

The automatic prompt may cite earlier identified messages by the same speaker in a single-reader session, excluding this turn's trace. Catch-all group roles cannot establish speaker identity. Other log rows and Markdown without a grant stay out. Authorize only folders or files whose entire contents may be quoted to the listed readers. Keep the policy outside the repository, in `<data>/memsearch-index/recall.json`, writable only by the operator. Use canonical absolute paths as keys.

```json
{
  "/srv/data/agents/example": {
    "index": "example",
    "readers": {
      "notes/shared": ["reader", "editor"],
      "notes/shared/draft.md": [],
      "works": ["reader", "editor"],
      "works/unpublished": ["editor"]
    }
  }
}
```

The longest path match wins. The role must already be allowed by the router. A persistent session also requires grants for all roles that can reuse the session. A document containing an owner-only or partner-fenced marker is skipped in automatic retrieval. An absent grant cannot be inferred from a filename, semantic similarity or another copy of the text. Keep confidential documents outside granted trees. Manual `kage-search` retains the local operator's existing working-tree access and separate `--keep` history.

The optional index name binds existing vectors and enrichment to a canonical repository even before its first nightly scan. Use one name for one repository. A conflicting passage header invalidates the binding. Without an explicit name, the repository recorded in the nightly store must match. Search never builds or downloads vectors.

## Enabling the optional local encoder

Set these in the trusted launch environment of the service and of standalone commands. Use absolute paths and an isolated interpreter with NumPy and FastEmbed already installed. A clean environment with no credentials is passed to the embedded Python worker. The cache must already contain the ONNX model for `google/embeddinggemma-300m`.

```sh
export KAGE_SEARCH_PYTHON=/opt/search/bin/python
export KAGE_SEARCH_MODEL_CACHE=/opt/search/models
```

The service uses one lazy worker, two encoder threads and a 180-second idle expiry. Each standalone command has its own process lifetime. A busy worker, a 10-second vector timeout or missing settings, packages, model or vectors leave the three lexical rankings usable. A 15-second overall deadline bounds automatic retrieval. At most two automatic scans can run together. A normal query is truncated to 384 characters for automatic lookup.

Under the bound index directory, `vec/` holds matching JSON and float16 NumPy files. The model dimension is 768. Use `gemma300-plain-c400` for text and `gemma300-enr-doc` for enrichment. Each row's normalized paragraph hash must still be present. An enrichment row also needs the first 16 hex digits of the current enrichment hash. The score is the mean of both similarities, falling back to the text score. With enrichment the vector rank contributes three votes in reciprocal rank fusion. Otherwise vectors lead, with a literal match protected. Automatic excerpts use lexical coverage or a cosine threshold of 0.50 as a heuristic. A hit alone cannot establish a fact.

Place plain fiction vectors with metadata `"scope":"works"` in `works/vec/` below the index. Fiction is ranked separately and marked in both outputs. Search it directly with `kage-search --path works "question"`. The first prompt has at most four excerpts of up to 200 characters each. Confirm the context and date in the cited file before relying on a passage.
