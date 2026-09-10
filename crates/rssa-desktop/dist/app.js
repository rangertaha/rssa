const invoke = window.__TAURI__.core.invoke;
const $ = (id) => document.getElementById(id);

function problem(message) {
  const box = $("problem");
  box.textContent = message ?? "";
  box.hidden = !message;
}

async function refresh() {
  try {
    const s = await invoke("status");
    $("counts").textContent =
      `${s.feeds} feed${s.feeds === 1 ? "" : "s"} · ${s.events} event${s.events === 1 ? "" : "s"}` +
      (s.unhealthy ? ` · ${s.unhealthy} failing` : "");
    // Which engine this is matters: quitting stops one the app started, and
    // leaves a daemon it joined still fetching.
    $("address").textContent = s.error
      ? ""
      : s.attached
        ? `using the rssa server on ${s.address}`
        : `listening on ${s.address}`;
    $("dot").className = "dot" + (s.error || s.unhealthy ? " bad" : "");
    problem(s.error);

    drawFeeds(await invoke("feeds"));
    drawEvents(await invoke("events"));
  } catch (e) {
    problem(String(e));
  }
}

function drawFeeds(feeds) {
  const body = $("feeds");
  body.textContent = "";
  if (!feeds.length) {
    const tr = body.insertRow();
    const td = tr.insertCell();
    td.colSpan = 5;
    td.className = "empty";
    td.textContent = "No feeds yet. Add one above.";
    return;
  }

  for (const f of feeds) {
    const tr = body.insertRow();
    tr.insertCell().textContent = f.title ?? f.url;
    tr.insertCell().textContent = (f.schedules ?? []).join(", ");
    const stored = tr.insertCell();
    stored.className = "num";
    stored.textContent = f.event_count;

    const state = tr.insertCell();
    state.className = "state" + (f.status === "ok" || f.status === "new" ? "" : " err");
    state.textContent = f.last_error ? `${f.status} — ${f.last_error}` : f.status;

    const actions = tr.insertCell();
    actions.className = "row-actions";
    actions.append(
      button("Fetch", () => act("fetch_now", f.url)),
      " ",
      button("Remove", () => act("remove_feed", f.url)),
    );
  }
}

// An event is one story: its URL is its identity, `title` and `summary` are
// what the site said, and `published` is the site's clock — `collected` is
// ours, and stands in when the site gave no date.
function drawEvents(events) {
  const box = $("events");
  box.textContent = "";
  if (!events.length) {
    const empty = document.createElement("div");
    empty.className = "empty";
    empty.textContent = "Nothing collected yet.";
    box.append(empty);
    return;
  }

  for (const e of events.slice(0, 25)) {
    const row = document.createElement("div");
    row.className = "item";
    const link = document.createElement("a");
    link.href = e.url;
    link.target = "_blank";
    link.rel = "noreferrer";
    link.textContent = e.title || "(untitled)";
    const when = document.createElement("div");
    when.className = "when";
    when.textContent = new Date(e.published ?? e.collected).toLocaleString();
    row.append(link, when);
    box.append(row);
  }
}

function button(label, onClick) {
  const b = document.createElement("button");
  b.type = "button";
  b.textContent = label;
  b.addEventListener("click", onClick);
  return b;
}

async function act(command, url) {
  try {
    problem(null);
    await invoke(command, { url });
    await refresh();
  } catch (e) {
    problem(String(e));
  }
}

$("add").addEventListener("submit", async (e) => {
  e.preventDefault();
  await act("add_feed", $("url").value);
  $("url").value = "";
});

refresh();
// The engine keeps working whether or not anyone is looking; this is just the
// window catching up with it.
setInterval(refresh, 5000);
