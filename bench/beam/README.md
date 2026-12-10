# Reproducing the BEAM runs

The README's benchmark section reports [BEAM-100K](https://arxiv.org/abs/2510.27246) runs of two Marrow
modes on [past.dev's open harness](https://github.com/pastdotdev/benchmarks), run unchanged. Every
number, and the Marrow settings below, come from [`results.json`](results.json).

## What you need

- Marrow 1.0.0 or later. `marrow import`, `marrow search --json`, `--whole-turn-tokens` and
  `marrow enrich` are not in earlier releases.
- A semantic build (`brew install aryawidjaja/marrow/marrow-semantic`, the Windows installer, or
  `cargo install ... --features embed-fastembed`). Both modes use on-device embeddings next to full-text
  search; check with `marrow status`.
- For extraction on (`marrow enrich on`), an API key for the extraction model, in `OPENROUTER_API_KEY` (or
  `MARROW_LLM_API_KEY`).
- The harness, with `openai/gpt-5.6-luna` as both the answer model and the judge.

## Protocol

20 conversations, 400 questions in 10 categories. Evidence budget 8,000 tokens, at most 100 results,
recall as of each question's time. One run per system. Paired comparisons use a conversation-clustered
bootstrap with 10,000 resamples.

## Marrow settings

Each conversation goes into its own store with `marrow import`, and each question is one
`marrow search`. The protocol's budget and recall time map to `--max-tokens 8000 --limit 100
--as-of <question time>` on every search.

No-LLM mode, which makes no LLM calls to store (embeddings run on your machine):

```sh
marrow --root <store> import --jsonl <conversation>.jsonl --chunk-tokens 120
marrow --root <store> search --json --weight 0.5 "<question>"
```

Cheap-LLM mode, which adds an extraction pass at import time (Claude Haiku 5.5 through OpenRouter, the
default, about $0.05 per conversation). `MARROW_ENRICH=llm` turns it on for one command; `marrow
enrich on` does the same for a store that already exists:

```sh
MARROW_ENRICH=llm marrow --root <store> import --jsonl <conversation>.jsonl --chunk-tokens 120 --enrich-all
marrow --root <store> search --json --weight 0.5 --group-turns --chronological --whole-turn-tokens 6000 "<question>"
```

Each line of the JSONL file is one turn: `{"id", "text", "occurred_at", "speaker", "role"}`, of which
only `id` and `text` are required.

## Publishing new results

Edit `results.json`, then regenerate the figures and the README block:

```sh
python3 bench/beam/charts.py
```
