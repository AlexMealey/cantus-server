# cantus-server

Backend of Cantus, a private, self-hosted music service for a small group of
invited people. It stores and serves music and never transcodes it.

## Development

Needs stable Rust and a C compiler (for the bundled SQLite).

```sh
cargo run                    # http://127.0.0.1:8080/api/v1/health
cargo test
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo run -- openapi         # update openapi.json after changing the API
```

`openapi.json` is the contract with the web app. A test fails if it is stale.
It includes the version from `Cargo.toml`, so update it after a version change.

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `CANTUS_LISTEN` | `127.0.0.1:8080` (image: `0.0.0.0:8080`) | IP address and port |
| `CANTUS_DATA_DIR` | `data` (image: `/data`) | Database, and later the music |
| `CANTUS_CORS_ORIGINS` | none | Comma-separated origins of the web app |
| `CANTUS_WEB_DIR` | none | Built web app to serve, with SPA fallback |
| `CANTUS_SERVER_NAME` | `Cantus` | Name shown to users |
| `CANTUS_LOG` | `info` | [Log filter](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html) |

Errors have one shape: `{"error": {"code": "not_found", "message": "..."}}`.
Programs should rely on `code`; `message` may change.

## Deployment

Needs Docker with Compose, a domain that points to the machine, and ports 80
and 443 open. Caddy obtains the TLS certificate.

```sh
cd deploy
cp .env.example .env         # then edit it
docker compose up -d --build
```

If the VPS has too little memory to compile, build the image elsewhere and
copy it with `docker save cantus-server | ssh <host> docker load`, then run
`docker compose up -d --no-build`.
