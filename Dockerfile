FROM rust:1-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release

FROM alpine:3.21
# A named volume mounted on /data inherits this owner, so the unprivileged user can write to it.
RUN apk add --no-cache ca-certificates && mkdir /data && chown nobody /data
ENV DB_PATH=/data/facts.db
COPY --from=builder /app/target/release/dino-trivia /usr/local/bin/dino-trivia
USER nobody
EXPOSE 8080
CMD ["dino-trivia"]
