# attricat-render tasks.

image_tag := "attricat-render:typst-0.15"

default: check

# Formatting, lints and every test.
check:
    cargo fmt --check
    cargo clippy --all-targets --locked -- -D warnings
    cargo test --locked

# Runs the service on 127.0.0.1:8080 with data in ./data.
run:
    RENDER_TOKEN="${RENDER_TOKEN:-dev-token}" \
    RENDER_DATA_DIR="${RENDER_DATA_DIR:-./data}" \
    RENDER_BIND="${RENDER_BIND:-127.0.0.1:8080}" \
    cargo run --release --locked

# Builds the container image.
image:
    docker build -t {{image_tag}} .

# Starts the service behind Caddy (TLS for render.mock.test on :9443).
up: image
    docker compose up -d

# Stops the compose stack (volumes are kept).
down:
    docker compose down

# Copies Caddy's local root certificate to ./caddy-root.crt.
caddy-root:
    docker compose cp caddy:/data/caddy/pki/authorities/local/root.crt ./caddy-root.crt
    @echo "$(pwd)/caddy-root.crt"
