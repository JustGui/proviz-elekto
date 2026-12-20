# Deployment

## Running the Server Manually

```bash
# SQLite (default, zero-infra) — port assigned by OS, printed to stdout
proviz-server --storage sqlite --db-path ./proviz.db

# Force a specific port
proviz-server --storage sqlite --db-path ./proviz.db --port 63130

# PostgreSQL (shares existing DB - tables are pz_* prefixed)
proviz-server --storage postgres --database-url "postgresql://user:pass@host/db"

# Via env vars
PROVIZ_STORAGE=postgres PROVIZ_DATABASE_URL=postgresql://... proviz-server
PROVIZ_PORT=63130 proviz-server  # force port
```

In all cases, the server prints `PROVIZ_PORT=<n>` to stdout immediately after binding.

## Environment Variables

| Variable | Default | Description |
|----------|---------|-------------|
| `PROVIZ_STORAGE` | `sqlite` | `sqlite` or `postgres` |
| `PROVIZ_DB_PATH` | `./proviz.db` | SQLite file path |
| `PROVIZ_DATABASE_URL` | — | PostgreSQL connection URL |
| `PROVIZ_PORT` | `0` (OS-assigned) | HTTP port; set to e.g. `63130` to force |
| `RUST_LOG` | — | Log level filter |
| `PROVIZ_PROVIDERS_DIR` | `./providers` | Directory of provider subdirectories (`brand.json` + `models.json`), used for auto-seeding and `POST /catalog/seed`/`refresh` |
| `PROVIZ_OPENROUTER_SYNC_SECS` | `3600` | Seconds between automatic OpenRouter catalog syncs (runs once at startup, then on this interval). No-op if `providers/openrouter/brand.json` isn't present — see [Providers](catalog-setup.md#openrouter-auto-synced-catalog) |
| `OPENROUTER_API_KEY` | — | Read by your application at call time to authenticate OpenRouter requests, same as any other provider's `api_key_env` |
| `PROVIZ_REQUESTY_SYNC_SECS` | `3600` | Same as `PROVIZ_OPENROUTER_SYNC_SECS`, for the Requesty provider |
| `PROVIZ_OVH_SYNC_SECS` | `3600` | Same, for OVHcloud AI Endpoints (public `/models`, no key). Merges into `providers/ovh/models.json`: curated fields are kept, prices and limits refreshed, new models added, vanished ones disabled |
| `PROVIZ_MISTRAL_SYNC_SECS` | `3600` | Same, for Mistral (needs `MISTRAL_API_KEY`). New chat and embedding models are added once Requesty's mirror gives them a price. Curated fields are kept and nothing is removed. See [Providers](catalog-setup.md#mistral-merged-new-models-added-automatically) |
| `REQUESTY_API_KEY` | — | Authenticates Requesty requests |

## Docker

### Pull from Docker Hub

```bash
docker pull justgu1/proviz-elekto:latest
```

### Run with PostgreSQL

```bash
docker run -d \
  --name proviz \
  -p 63130:63130 \
  -e PROVIZ_STORAGE=postgres \
  -e PROVIZ_DATABASE_URL="postgresql://user:pass@host/db" \
  justgu1/proviz-elekto:latest
```

### Docker Compose (recommended)

```yaml
services:
  proviz:
    image: justgu1/proviz-elekto:latest
    ports:
      - "63130:63130"
    environment:
      PROVIZ_STORAGE: postgres
      PROVIZ_DATABASE_URL: postgresql://user:pass@db/mydb
      PROVIZ_PORT: 63130
    depends_on:
      - db

  db:
    image: postgres:16-alpine
    environment:
      POSTGRES_USER: user
      POSTGRES_PASSWORD: pass
      POSTGRES_DB: mydb
    volumes:
      - pgdata:/var/lib/postgresql/data

volumes:
  pgdata:
```

### Python client with Docker

Point the Python client at the running container using env vars or constructor args:

```python
import os
from proviz_elekto import ProvizElekto

# Via env vars (no code change needed)
# PROVIZ_HOST=proviz PROVIZ_PORT=63130

# Or via constructor
pz = ProvizElekto(host="proviz", port=63130)
```

`PROVIZ_HOST` and `PROVIZ_PORT` env vars are read automatically; a non-localhost host with a
non-zero port skips subprocess spawning and attaches directly to the running container.

### Build the image locally

```bash
docker build -t proviz-elekto .
docker run -p 63130:63130 -e PROVIZ_DATABASE_URL=postgresql://... proviz-elekto
```

## Building from Source

```bash
git clone https://github.com/JustGui/proviz-elekto
cd proviz-elekto

# Build server + CLI
cargo build --release

# Run server
./target/release/proviz-server --storage sqlite --db-path ./dev.db

# Run CLI
./target/release/proviz --help

# Build Python wheel (requires maturin)
pip install maturin
cd python && maturin build --release
```
