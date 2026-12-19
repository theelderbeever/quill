# Quill

A Rust-native, multi-database SQL editor. Each connection runs SQL natively on its
database; DataFusion serves local files and object stores.

## Testing

Run unit tests and doctests without external database services:

```sh
cargo test --workspace
```

Database integration tests are ignored by default. They create and remove test
fixtures, so run them against the development Compose services, not a production
database. Avoid running multiple copies of the integration suite simultaneously.

### Compose with TLS

Generate local certificates and start the services:

```sh
just docker --tls
```

Wait for the databases to finish starting, then run:

```sh
QUILL_TEST_TLS=1 cargo test -p quill-providers --test metadata -- --ignored
```

The tests verify catalog, schema, table, and column discovery for Postgres, MySQL,
ClickHouse, and Cassandra (the Compose Scylla service), including missing-table errors. They use the local
CA in `docker/tls/certs/ca.pem` for the services configured with TLS. Postgres uses
plaintext in the current Compose setup.

Run every database test, including per-driver execution:

```sh
QUILL_TEST_TLS=1 cargo test --no-fail-fast -p quill-providers -- --ignored
```

### Compose without TLS

Start only the base configuration:

```sh
just docker
```

Wait for the databases to finish starting, then run without `QUILL_TEST_TLS`:

```sh
cargo test -p quill-providers --test metadata -- --ignored
```

### Checks and cleanup

```sh
cargo fmt --all -- --check
cargo check --workspace
```

Stop the development services when finished:

```sh
docker compose -f docker-compose.yaml -f docker-compose.tls.yaml down
```

Postgres connections default to `sslmode = "require"`: TLS is required, without
server certificate verification. Set `sslmode = "verify-ca"` to verify the trust
chain or `"verify-full"` to also verify the hostname. `"disable"` selects plaintext;
`"prefer"` allows the driver to fall back to plaintext.

```toml
[connection.app]
kind = "postgres"
host = "db.example.com"
database = "app"
user = "app"
sslmode = "verify-full"

[connection.app.tls]
ca_cert = "/path/to/ca.pem" # Optional; otherwise use system trust roots.

# Optional client identity for mutual TLS:
# [connection.app.tls.identity]
# cert = "/path/to/client.pem"
# key = "/path/to/client.key"
```

The typed `sslmode` setting takes precedence over `params.sslmode`. Other providers
retain their existing TLS defaults.

Secret fields (`password`, object store keys and tokens, and object store `options`)
accept a literal or an external source, resolved each time the connection opens:

```toml
password = "hunter2"                                       # literal
password = { env = "APP_DB_PASSWORD" }                     # environment variable
password = { file = "/run/secrets/app-db" }                # file contents
password = { command = ["op", "read", "op://app/db/pw"] }  # command stdout
```

See [serde-secret](https://github.com/theelderbeever/serde-secret) for details.

Every path in a connection file (TLS certificates and keys, SQLite databases,
DataFusion local stores, secret `file` sources, `queries`) expands a leading `~`
to the home directory and resolves relative paths against the directory of the
connection file.
