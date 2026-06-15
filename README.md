# localhost

A localhost forward proxy that maps `localhost:8888/<service>/<rest>` to
remote LAN backends. Routes are declared in a TOML file and hot-reloaded
on change.

## Quick start

    cargo build --release
    cp localhost.toml.example localhost.toml
    ./target/release/localhost --config localhost.toml

Then:

    curl http://localhost:8888/order-svc/v1/customers/42

## Config

See `localhost.toml.example`. Env vars are interpolated with `${VAR}`;
use `$${` for a literal `${`. Missing vars cause a fail-fast at load.

## Logs

Set `RUST_LOG=localhost=debug` for verbose output. Default is
`localhost=info,warn`. Logs go to stderr.

## Limitations (v0)

- HTTP/1.1 only on the listener. HTTP/2 to the backend is negotiated by
  `reqwest`.
- WebSocket upgrades return `501 Not Implemented`.
- No admin/health endpoints.
