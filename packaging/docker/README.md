# Docker Development Guide

This guide builds and runs the betterlite proxy with Docker and Docker Compose. Run every command from this directory, `packaging/docker/`, where the Compose files are.

## Quickstart

Just want to run the proxy? This guide builds from source. To run the published image instead, use `docker-compose.quickstart.yml` in this directory, the two-service stack (proxy and Postgres):

```bash
curl -sSLO https://raw.githubusercontent.com/betterlite-ai/betterlite/main/packaging/docker/docker-compose.quickstart.yml
printf 'LITELLM_MASTER_KEY=sk-%s\nLITELLM_SALT_KEY=sk-%s\n' "$(openssl rand -hex 32)" "$(openssl rand -hex 32)" > .env
docker compose -f docker-compose.quickstart.yml up -d
```

Compose reads `.env` from this directory. Keep it: regenerating `LITELLM_SALT_KEY` makes credentials already stored in the database unreadable.

## Prerequisites

- Docker
- Docker Compose

## Building and Running the Application

To build and run the proxy from source, use the `docker-compose.yml` in this directory. It builds the runtime stage of `packaging/docker/Dockerfile`.

### 1. Set the Master Key

The proxy refuses to start without a master key, and that key signs and validates the tokens it issues. Create a `.env` file in this directory with:

```
LITELLM_MASTER_KEY=your-secret-key
```

Replace `your-secret-key` with a strong, randomly generated secret.

### 2. Build and Run the Containers

```bash
docker compose up -d --build
```

This command will:

- Build the image from `packaging/docker/Dockerfile` and start the `litellm`, `db` and `prometheus` services in detached mode (`-d`).
- Publish the proxy on port 4000, Postgres on port 5432 and Prometheus on port 9090, and keep the database in the `litellm_postgres_data` volume.
- The `--build` flag ensures that the image is rebuilt when the Dockerfile or the application code changes.

### 3. Verifying the Application is Running

Check the status of the running containers:

```bash
docker compose ps
```

To view the logs of the `litellm` container:

```bash
docker compose logs -f litellm
```

### 4. Stopping the Application

Stop the running containers:

```bash
docker compose down
```

## Hardened / Offline Testing

To check changes against non-root users, read-only root file systems and restricted egress, run the hardened overlay on top of `docker-compose.yml`:

```bash
docker compose -f docker-compose.yml -f docker-compose.hardened.yml build --no-cache
docker compose -f docker-compose.yml -f docker-compose.hardened.yml up -d
```

This setup:

- Builds the runtime stage of `packaging/docker/Dockerfile.non_root`. The image carries the `betterlite` and `betterlite-db-admin` binaries, and its final `USER` is a numeric uid, so clusters that enforce `runAsNonRoot` accept it.
- Runs the proxy with a read-only root file system, every capability dropped and `no-new-privileges`, as user `101:101` with the supplementary group `2345`.
- Gives the proxy only two writable tmpfs mounts:
  - `/app/cache`, backing `XDG_CACHE_HOME`
  - `/app/migrations`, backing `LITELLM_MIGRATION_DIR`
- Serves the admin UI and assets from read-only paths:
  - `/var/lib/litellm/ui`, the UI bundle copied in at build time
  - `/var/lib/litellm/assets`, the assets folder
- Mounts `proxy_server_config.yaml` from this directory read-only at `/app/config.yaml`.
- Routes outbound traffic through the local `squid` service, with `HTTP_PROXY` and `HTTPS_PROXY` set to `http://squid:3128`.

## Troubleshooting

- **The proxy refuses to start and names `LITELLM_MASTER_KEY`**: betterlite exits with `betterlite refused to start: no master key is set` until a master key is configured. Create a `.env` file in this directory with `LITELLM_MASTER_KEY` set, as in step 1. Compose loads `.env` from this directory, not from the repository root.
- **`docker compose` cannot find `docker-compose.yml`**: run the commands from this directory, `packaging/docker/`; the Compose files are not in the repository root.
