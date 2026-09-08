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
      `${s.feeds} feed${s.feeds === 1 ? "" : "s"} · ${s.objects} object${s.objects === 1 ? "" : "s"}` +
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
    drawObjects(await invoke("objects"));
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
    stored.textContent = f.object_count;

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

// An object's fields live in `properties`, keyed by whatever its type declares,
// rather than at the top level. `title` and `url` are what an `article` calls
// them; a different kind may not have either, so both are guarded.
function drawObjects(objects) {
  const box = $("objects");
  box.textContent = "";
  if (!objects.length) {
    const empty = document.createElement("div");
    empty.className = "empty";
    empty.textContent = "Nothing fetched yet.";
    box.append(empty);
    return;
  }

  for (const o of objects.slice(0, 25)) {
    const p = o.properties ?? {};
    const row = document.createElement("div");
    row.className = "item";
    const link = document.createElement("a");
    link.href = p.url ?? "#";
    link.target = "_blank";
    link.rel = "noreferrer";
    link.textContent = p.title ?? p.full_name ?? p.name ?? "(untitled)";
    const when = document.createElement("div");
    when.className = "when";
    when.textContent = new Date(p.published_at ?? o.fetched_at).toLocaleString();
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
