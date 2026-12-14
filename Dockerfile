# syntax=docker/dockerfile:1

FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY fonts ./fonts
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked \
    && install -D target/release/attricat-render /out/attricat-render

FROM debian:trixie-slim
RUN useradd --system --uid 10001 --user-group --home-dir /nonexistent --shell /usr/sbin/nologin render \
    && install -d -o render -g render -m 0750 /var/lib/attricat-render
COPY --from=build /out/attricat-render /usr/local/bin/attricat-render
COPY LICENSE /usr/share/doc/attricat-render/LICENSE
COPY fonts/OFL.txt /usr/share/doc/attricat-render/fonts-OFL.txt
ENV RENDER_DATA_DIR=/var/lib/attricat-render \
    RENDER_BIND=0.0.0.0:8080
VOLUME /var/lib/attricat-render
EXPOSE 8080
USER render:render
ENTRYPOINT ["/usr/local/bin/attricat-render"]
