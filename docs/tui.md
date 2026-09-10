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
| **Events/min** | Events stored per minute over the last five minutes |
| **Errors** | Share of recent runs that failed; red past 10% |

Beneath them, one line of counts: feeds tracked, how many are failing, how many
are in backoff, and **Events** — the total stored.

The queue meter is the one to watch. It filling up is the signal that the engine
is undersized, and it turns colour well before it starts
[dropping runs](messaging.md).

## Views

`Tab` and `Shift-Tab` cycle five panes:

- **Feeds** — the main table. Sortable, filterable, and where the F-keys act.
  `Enter` on a feed scopes the Events view to what that feed collected.
- **Events** — what has been collected, newest first, one row per story. The
  first column is a three-character flag column in mutt's style: `N` for a
  story you have not read, `*` for one you starred, `!` for one marked
  invalid — by a stage that doubted it, or by you. `Enter` opens the story
  full screen. The reader is pinned to the story you chose, not to the row: the
  list is newest-first and reloads under you, so the row moves while you read.
- **Domains** — feeds, events and failures aggregated per host.
- **Plugins** — what this build has installed and what the config enables.
- **Log** — recent engine events, coloured by severity.

## Keys

```
Tab / Shift-Tab    next / previous view
↑ ↓  k j           move            PgUp PgDn    page
Home End  g G      first / last    Enter        drill in
Esc  q             back out one level — clears the filter first, then the
                   scope; q quits at the top

Feeds
  F5  t            tree: discovered URIs indented under their parent
  F6  s            cycle the sort column        r   reverse
  F7  f            fetch now (ignores backoff)
  F8  e            enable / disable
  F9  d            delete — asks first

Events
  Enter            read it full screen
  m                mark read / unread
  *                star / unstar
  !                mark valid / invalid
  o                open in $BROWSER

Reader
  Space  -         page down / up          j k     line down / up
  J  K             next / previous story   g       top
  o  *  !          as in the list          Esc q   back to the list

F3  /              search        F4   filter
F1  ?              help (j/k or Space scrolls it)
R                  reload everything from the server
F10                quit from anywhere
```

Sorting by status puts trouble first: `ERR`, then `WAIT`, then the healthy ones.
The reason to open the TUI is usually to find what is broken.

Search (`F3`) is the server's BM25 search over titles and summaries, and shows
its hits in the Events view; filter (`F4`) narrows whatever is on screen by
substring. Both clear with `Esc`.

## Live, not polled

One `select!` loop covers three sources: the keyboard, the
[SSE event stream](api.md), and a 10 Hz redraw timer. Nothing blocks anything
else, and the display updates because the engine pushed something — not because
the TUI asked. An `events_stored` frame reloads the Events view — cheaper than
splicing URLs into a list that is only ever a few hundred rows, and skipped
while a search is showing so the hits stay put; a `job_progress` frame goes to
the status line rather than the log, because a deep crawl sends thousands of
them.

If the stream cannot be opened the TUI still works, saying so in its status line
rather than refusing to start. It also re-syncs every 30 seconds, and whenever
the stream says it `lagged`, so a missed event cannot leave the display
permanently stale.

## When there is no server

The TUI is an [API client](architecture.md). With no daemon running it says so
before taking over the screen — an error rendered inside an alternate screen
that is then torn down is an error nobody reads:

```
cannot reach the rssa server at http://127.0.0.1:8787

Start it with `rssa server`, or point at another one with --server.
```
