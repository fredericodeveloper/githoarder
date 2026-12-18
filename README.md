# GitHoarder

Self-hosted service that mirrors git repositories on a schedule and keeps a
safety net of their history: whenever a repository is **force-pushed**,
GitHoarder snapshots the outgoing state into a `git bundle` before anything is
overwritten.

![Repositories dashboard](screenshots/dashboard.png)

## Features

- **Scheduled mirroring**: each repo polls on its own interval; mirror *all
  branches*, the *default branch only*, or one *chosen branch*.
- **Force-push protection**: every detected rewrite is bundled before the
  local mirror moves, and the bundle is downloadable.
- **Private repositories**: per-user credentials stored server-side.
- **Live progress**: clone and sync progress streams to the page; no reloads.
- **Downloads**: the current state as a zip, or any historical bundle.
- **Self-contained**: one binary with an embedded SQLite database and UI;
  light/dark themes included.

## Force-push protection

When a sync sees a rewritten history, GitHoarder writes a `git bundle` of the
outgoing state **before** the mirror moves; nothing is ever lost silently.
The repo page lists every bundle; download one to restore the previous history.

![Repository page with a force-push bundle](screenshots/repository.png)

## Private repositories

Add stored credentials (prefer a scoped, read-only access token over your
account password) and attach them to a repo when adding it. They are stored
in GitHoarder's database on this server.

![Credentials page](screenshots/credentials.png)

## Quick start (Docker)

```sh
mkdir -p githoarder && cd githoarder
curl -O https://raw.githubusercontent.com/fredericodeveloper/githoarder/refs/heads/main/docker-compose.yml
docker compose up -d
```

Open http://localhost:3000 and register the first account; it becomes the admin.

## Install from source

```sh
git clone https://github.com/fredericodeveloper/githoarder
cd githoarder
bun run build
cargo install --path .
# Now you can run githoarder from anywhere
githoarder --backups-dir ./backups --data-dir ./data
```