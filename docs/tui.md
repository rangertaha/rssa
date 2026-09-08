# The TUI

![The TUI layout](diagrams/tui.svg)

Run `rssa` with no arguments.

The shape is htop's, deliberately: coloured meters across the top, a dense
sortable table below, an F-key footer. The idiom fits because the questions are
the same ones — what is running right now, what is stuck, and what do I do about
it.

## The meters

| Meter | Reads |
|---|---|
| **Fetch** | Fetches in flight against `scheduler.max_concurrent` |
| **Queue** | Jobs waiting against `engine.fetch_jobs`. Yellow past 40%, red past 75% |
| **Objects/min** | Throughput over the last five minutes |
| **Errors** | Share of sources currently failing or in backoff |

The queue meter is the one to watch. It filling up is the signal that the engine
is undersized, and it turns colour well before it starts
[dropping runs](messaging.md).

## Views

`Tab` and `Shift-Tab` cycle five panes:

- **Feeds** — the main table. Sortable, filterable, and where the F-keys act.
- **Objects** — what has been collected, newest first. `Enter` opens the article
  full screen and `t` tags it. Both are pinned to the article you chose, not to
  the row: the list is newest-first and reloads under you, so the row moves
  while you read. Closing the tagger returns you to the article rather than to
  the index.
- **Domains** — feeds, objects and failures aggregated per host.
- **Topics** — the tag vocabulary. `n` adds one, `e` edits its description,
  `F9` deletes it. Nothing derives a topic; `t` on an object is what puts one on.
  The USED column counts the objects carrying each one.
- **Plugins** — what this build has installed and what the config enables.
- **Log** — recent engine events, coloured by severity.

## Keys

```
Tab / Shift-Tab    next / previous view
↑ ↓  k j           move            PgUp PgDn    page
Home End  g G      first / last    Enter        drill in
Esc                back — clears the filter first, then the scope

Feeds
  F5  t            tree: discovered URIs indented under their parent
  F6  s            cycle the sort column        r   reverse
  F7  f            fetch now (ignores backoff)
  F8  e            enable / disable
  F9  d            delete — asks first

Objects
  m                mark read / unread
  *                star
  o                open in $BROWSER
  Enter            read it full screen: Space/- page, J/K next/previous
  t                tag it: Space toggles a topic, Esc goes back

F3  /              search        F4   filter
F1  ?              help (j/k or Space scrolls it)
F10 q              quit
```

Sorting by status puts trouble first: `ERR`, then `WAIT`, then the healthy ones.
The reason to open the TUI is usually to find what is broken.

## Live, not polled

One `select!` loop covers three sources: the keyboard, the
[SSE event stream](api.md), and a 10 Hz redraw timer. Nothing blocks anything
else, and the display updates because the engine pushed something — not because
the TUI asked.

If the stream cannot be opened the TUI still works, saying so in its status line
rather than refusing to start. It also re-syncs every 30 seconds, so a missed
event cannot leave the display permanently stale.

## When there is no server

The TUI is an [API client](architecture.md). With no daemon running it says so
before taking over the screen — an error rendered inside an alternate screen
that is then torn down is an error nobody reads:

```
cannot reach the rssa server at http://127.0.0.1:8787

Start it with `rssa server`, or point at another one with --server.
```
