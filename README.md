# dino-facts

![DinoFacts displaying a dinosaur fact in a terminal greeting](docs/terminal-demo.gif)

A keyless dinosaur trivia API in the spirit of [wttr.in](https://github.com/chubin/wttr.in).
One small Rust binary serves bite-sized facts harvested from Wikipedia to terminals, scripts and browsers.

```text
$ curl -s https://dinofacts.fyi/ankylosaurus

  🦕 DINO TRIVIA: ANKYLOSAURUS (Description)
  ╭──────────────────────────────────────────────────────╮
  │ The club of the largest specimen may have been 57 cm │
  │ (22+1⁄2 in) wide.                                    │
  ╰───────────────────┬──────────────────────────────────╯
```

## Usage

| Request | Result |
|---|---|
| `curl https://dinofacts.fyi/` | Random fact as an ANSI speech-bubble card |
| `curl https://dinofacts.fyi/stegosaurus` | Random fact about one dinosaur |
| `curl "https://dinofacts.fyi/?q"` | One plain line, for `.bashrc` or a MOTD |
| `curl "https://dinofacts.fyi/?format=json"` | `{dino, category, fact, wiki_url, permalink}` |
| `curl "https://dinofacts.fyi/?format=text"` | Force the terminal card |
| [Open in a browser](https://dinofacts.fyi/) | Dark-mode HTML card |
| [Live stats](https://dinofacts.fyi/stats) | Last-24h requests, Wikipedia calls and reservoir size |

`curl`, `wget`, `httpie` and `fetch` user agents get the terminal card automatically.
Use the “Link to this fact” link in the browser or the JSON `permalink` field to share a specific fact.
If that fact has since been replaced, the link falls back to another fact about the same dinosaur.

## Run

Run these commands from the repository root (the directory containing `Cargo.toml`).
With the Rust toolchain installed, start the server without Ollama:

```bash
cargo run --release
```

It listens on `0.0.0.0:8080` by default. In a second terminal:

```bash
curl -s http://localhost:8080/
curl -s "http://localhost:8080/?q"
curl -s "http://localhost:8080/?format=json"
curl -s http://localhost:8080/ankylosaurus
```

Open [localhost:8080](http://localhost:8080/) for the HTML card or
[localhost:8080/stats](http://localhost:8080/stats) for telemetry.
For any example in Usage, replace `https://dinofacts.fyi` with `http://localhost:8080` to use your local server.
Keep `OLLAMA_URL` unset for heuristic-only extraction. A seed fact is available immediately;
the background harvester fills the pool from Wikipedia. A specific-dinosaur request may wait for its first fetch.

For a local Docker server without Ollama:

```bash
docker build -t dino-trivia .
docker run --rm -p 127.0.0.1:8080:8080 dino-trivia
```

To run with the Ollama sidecar:

```bash
docker compose up --build -d
```

The compose file starts [Ollama](https://ollama.com) and pulls a ~2 GB model on first start.
It publishes the API on `127.0.0.1:8080` and includes production Traefik/Cloudflare settings.
For local Compose use, remove `CLIENT_IP_HEADER` so the rate limiter uses the connecting address.
If adapting Compose to run without Ollama, also remove `depends_on`, the `ollama` service and the `OLLAMA_*` lines.

## Configuration

| Variable | Default | Purpose |
|---|---|---|
| `BIND_ADDR` | `0.0.0.0:8080` | Listen address |
| `WIKI_USER_AGENT` | `dino-trivia/1.0 (https://dinofacts.fyi; hello@radomski.dev) reqwest/0.12` | Sent to Wikipedia; Wikimedia expects a real contact |
| `DB_PATH` | `:memory:` (`/data/facts.db` in the Docker image) | SQLite file that keeps harvested facts across restarts; `:memory:` keeps nothing |
| `OLLAMA_URL` | unset | Enables LLM fact extraction, e.g. `http://ollama:11434` |
| `OLLAMA_MODEL` | `qwen2.5:3b-instruct` | Model the worker asks for |
| `CLIENT_IP_HEADER` | unset | Header carrying the real client IP behind a proxy (e.g. `CF-Connecting-IP`); unset keys the rate limit on the connecting address |
| `OLLAMA_NUM_THREAD` | `2` | Inference threads; keep equal to the sidecar's CPU limit (sized for a 2 vCPU / 8 GB host) |

## How it works

- **Reservoir.** `GET /` reads a random fact from an in-memory pool (capped at 20,000 facts, enough for every genus), so requests never wait on the network. Re-harvesting a dinosaur replaces its facts, and when the pool is full random old facts are evicted so it keeps rotating.
- **Harvester.** A background task reads the ~1,400 genera in Wikipedia's "Dinosaur genera" category, harvests a built-in set of well-known ones first and the rest in random order (one new article per 45 s, so the full list takes about 17 hours), and fills the pool and a per-dinosaur cache. Each article is fetched once. `GET /{dino}` harvests on demand; concurrent misses for one name share a single fetch.
- **Storage** (`src/db.rs`). Every genus from the harvester's list is saved to SQLite and loaded back at startup, so a restart needs no Wikipedia calls or LLM work. Other names visitors ask for stay in memory only. Delete the database file to harvest everything again, for example after changing the ranking.
- **Wikipedia etiquette.** Custom User-Agent, at most 2 concurrent requests and a 350 ms pause between calls.
- **Ranking** (`src/extract.rs`). Sentences are scored on trivia vocabulary, measurements, superlatives and whether they name the dinosaur. Scholarly hedging, specimen codes, citations and context-dependent openers are rejected, and the best 8 per dinosaur are kept.
- **LLM upgrade** (`src/llm.rs`, optional). After the heuristic facts are cached, one worker asks the model for 3-5 facts per article and swaps them in. A fact is kept only if every number and about 85% of its longer words appear in the source article, so invented trivia is dropped. If it returns too little, the heuristic facts stay. Each dinosaur goes through the model once; the backlog is stored in the database, so it survives restarts and waits while the sidecar is down.
- **Telemetry** (`src/stats.rs`). A fixed ring of 1,440 one-minute atomic slots covers 24 hours with no allocation and no disk writes.
- **Limits.** Per-IP rate limit with a burst of 40, then 3 requests/s (one every 333 ms); over-limit requests get an immediate `429` with `Retry-After`. No external services besides Wikipedia and the optional sidecar.

## Running behind a proxy

By default the rate limiter keys on the connecting address, so behind Traefik or Cloudflare every visitor would share one bucket. Set `CLIENT_IP_HEADER` to the header your proxy overwrites with the real client IP (`CF-Connecting-IP` behind Cloudflare). Only do this if the origin is reachable solely through that proxy; otherwise a client can forge the header to dodge the limit. A missing or unparsable header falls back to the connecting address.

## Development

```bash
cargo test
```

Tests run in memory with no network access: the extractor, storage, grounding check, stats ring, renderer and routes are all covered.

```text
src/main.rs     wiring, handlers, Wikipedia harvesting
src/db.rs       SQLite storage and the LLM backlog
src/extract.rs  sentence splitting, scoring and ranking
src/genera.rs   genus discovery from Wikipedia's category
src/llm.rs      Ollama worker and grounding check
src/render.rs   ANSI, HTML, JSON and stats rendering
src/reservoir.rs bounded, rotating pool behind GET /
src/stats.rs    24h rolling telemetry
```

## License and attribution

The project code is available under the [MIT License](LICENSE).

Facts come from Wikipedia and are available under [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/); each fact links back to its source article.
