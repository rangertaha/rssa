# rssa desktop

The news service, running in the background, with a window to watch it.

```bash
cd crates/rssa-desktop
cargo tauri dev        # run it
cargo tauri build      # bundle it
```

It is **not** part of the root workspace, and `cargo test --workspace` at the
top of the repository does not build it. That is deliberate: it needs GTK and
WebKitGTK development libraries, and making the daemon's own test suite depend
on a desktop toolchain would be a poor trade for one optional front end. See the
`exclude` in the root `Cargo.toml`.

On Debian and Ubuntu the libraries are:

```bash
sudo apt install libwebkit2gtk-4.1-dev libsoup-3.0-dev libgtk-3-dev \
                 libayatana-appindicator3-dev librsvg2-dev
```

## What it does

One process. The engine — scheduler, downloaders, pipeline, exporters — runs on
a task inside the app, and the window is a client of the same HTTP API the CLI
and the MCP server use.

Tauri's usual answer for "run a background program" is a sidecar: ship the
`rssa` binary alongside the app and spawn it. That means two binaries to
install, a port to agree between them, a child to notice the death of and to
kill on the way out. None of it is necessary here, because `rssa-server` is a
library: `Server::bind` returns a value and `serve` is a future. The app binds a
loopback port the kernel chooses, spawns the future, and cancels it on exit.

It reads and writes through `rssa_client` rather than reaching into the store,
so there is one way to get at the data rather than two to keep correct.

## The same installation as the daemon

It loads the config the same way `rssa server` does, so the feeds you add in the
window are the feeds `rssa feed list` shows. Do not run both at once against one
database — the store admits a single writer, which is the whole reason the
daemon owns it.

## When the daemon is already running

The store takes a single writer — surrealkv holds an exclusive lock on the data
directory — so two engines on one installation is not a thing that can work. It
is also the normal case, because the app and `rssa server` are documented as the
same installation.

So the app asks before it binds. If something is answering `/healthz` on the
`listen` address in the config, it joins that daemon and uses it; otherwise it
starts an engine of its own on a loopback port the kernel picks. The window says
which — "using the rssa server on …" against a daemon it joined, "listening on
…" against its own — because it changes what quitting does: an engine the app
started is stopped on the way out, and one it joined is left fetching.

Before this, launching the app while the daemon was running failed inside
Tauri's setup hook with `LOCK is already locked by another process`, which
becomes a panic and no window at all.

## In the background

Closing the window hides it; the engine keeps fetching. Quit from the tray icon.
A feed on `@hourly` that only polls while you are looking at it is not a news
service.

## The window

`dist/` is plain HTML, CSS and JavaScript — no npm, no bundler, no build step.
That is a deliberate choice for a window this small: the frontend is three files
you can open in an editor, and `cargo build` is the whole toolchain.

Two consequences are worth knowing before editing it, because both fail
silently — the window renders, and simply never calls Rust:

- **`withGlobalTauri` is on** in `tauri.conf.json`. Without a bundler there is
  no `import` of `@tauri-apps/api`, so the API has to arrive as the
  `window.__TAURI__` global, and Tauri v2 does not inject it unless asked.
- **The CSP is `default-src 'self'`**, which blocks inline `<script>` and
  `<style>`. That is why the CSS and JS are files rather than tags in the head.
  Adding an inline handler will stop the window working without an error you
  can see from Rust.

## Tests

```sh
cd crates/rssa-desktop
cargo test
```

The crate is deliberately outside the root workspace (see the `exclude` in the
top-level `Cargo.toml`, which keeps the GTK/WebKit system dependencies off the
daemon's build), so **`cargo test --workspace` at the root does not run these**.
They have to be run here, and forgetting is easy.

> **There are currently none.** They were removed with the rest of the suite
> during the entity-graph refactor (`da18720`). What was there is worth
> restoring, and the seam that made it possible should be preserved when it is:
> the command bodies live as methods on `Running` rather than inside the
> `#[tauri::command]` functions, because a command can only be called by a
> webview and nothing in a test can construct a `State`. The tests started a
> real engine on a temporary directory and drove those methods, so what they
> exercised was what the buttons do.
>
> One of them is worth rewriting first: it reproduced the crash where launching
> the app while `rssa server` was running died with `LOCK is already locked by
> another process` and no window at all.
