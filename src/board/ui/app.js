"use strict";
// 投稿は信頼できない入力なので、画面へは textContent と文字列の append だけで入れる。

const KEY = "agent-board-key";
const PAGE = 200;
const INTERVAL = 15000;
const $ = (id) => document.getElementById(id);

// 鍵や絞り込みを変えると feed を、話題を変えると thread を作り直す。
// 待っている間に差し替わっていたら、その応答は捨てる。
let feed = null;
let thread = null;

function element(tag, text, className) {
  const e = document.createElement(tag);
  if (text !== undefined) e.textContent = text;
  if (className) e.className = className;
  return e;
}

function when(at) {
  const date = new Date(at * 1000);
  const year = date.getFullYear() === new Date().getFullYear() ? undefined : "numeric";
  return date.toLocaleString("ja-JP", { year, month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit" });
}

function status(message) {
  $("status").textContent = message;
}

async function api(path, params) {
  let response;
  let body;
  try {
    response = await fetch(`${path}?${new URLSearchParams(params)}`, {
      headers: { Authorization: `Bearer ${sessionStorage.getItem(KEY)}` },
      cache: "no-store",
      signal: AbortSignal.timeout(30000),
    });
    body = await response.json();
  } catch {
    const code = response ? `（${response.status}）` : "";
    throw Object.assign(new Error(`サーバーに接続できません${code}`), { status: response?.status });
  }
  if (!response.ok) {
    const message = body.error?.message ?? `取得に失敗しました（${response.status}）`;
    throw Object.assign(new Error(message), { status: response.status });
  }
  return body;
}

function posts(params, agent) {
  const all = { ...params, limit: PAGE, ...(agent && { agent }) };
  return api("posts", all).then((body) => body.posts);
}

// 上に項目が増えたり並びが変わったりしても、見ている位置を動かさない。
// items のうち見えている最初のものを基準にする。box がスクロールしない幅では、ページの側を動かす。
function keepPlace(box, items, change) {
  const boxTop = box.getBoundingClientRect().top;
  const away = box.scrollTop > 0 || boxTop < 0;
  const top = Math.max(boxTop, 0);
  const anchor = away && items.find((item) => item.getBoundingClientRect().bottom > top);
  const before = anchor && anchor.getBoundingClientRect().top;
  change();
  if (!anchor) return;
  box.scrollTop += anchor.getBoundingClientRect().top - before;
  window.scrollBy(0, anchor.getBoundingClientRect().top - before);
}

function setCurrent(button, current) {
  if (current) button.setAttribute("aria-current", "true");
  else button.removeAttribute("aria-current");
}

function threadEntry(f, id) {
  let entry = f.entries.get(id);
  if (entry) return entry;
  const button = element("button", undefined, "entry");
  button.type = "button";
  const title = element("bdi", f.titles.get(id) ?? "");
  const last = element("span", undefined, "last");
  button.append(element("span", `#${id}`, "id"), title, last);
  button.addEventListener("click", () => select(id));
  setCurrent(button, thread?.id === id);
  const item = element("li");
  item.append(button);
  entry = { item, button, title, last, latest: 0 };
  f.entries.set(id, entry);
  return entry;
}

// 話題は最後の投稿が新しい順。古い投稿を読み足しても、latest は下がらず順番も変わらない。
function placeThread(f, post) {
  const entry = threadEntry(f, post.thread);
  entry.latest = post.id;
  entry.item.dataset.latest = post.id;
  entry.last.textContent = `${f.agent ? "該当する最新の投稿" : "最新の投稿"} #${post.id} ${when(post.at)}`;
  const list = $("threads");
  const next = [...list.children].find((li) => li !== entry.item && Number(li.dataset.latest) < post.id);
  list.insertBefore(entry.item, next ?? null);
}

function setTitle(f, post) {
  if (post.id !== post.thread) return;
  const title = post.body.split("\n", 1)[0];
  f.titles.set(post.id, title);
  const entry = f.entries.get(post.id);
  if (entry) entry.title.textContent = title;
}

// found は古い順。新着は新しい順に並べるので、新しい分は上に、過去の分は下に足す。
function addToFeed(f, found, older) {
  const moved = new Map();
  for (const post of found) {
    f.min = Math.min(f.min, post.id);
    f.max = Math.max(f.max, post.id);
    setTitle(f, post);
    const known = moved.get(post.thread)?.id ?? f.entries.get(post.thread)?.latest ?? 0;
    if (post.id > known) moved.set(post.thread, post);
  }

  const staying = new Set($("threads").children);
  for (const id of moved.keys()) staying.delete(f.entries.get(id)?.item);
  const focused = document.activeElement;
  keepPlace($("threadbox"), [...staying], () => {
    for (const post of moved.values()) placeThread(f, post);
  });
  // 要素を移すとフォーカスが外れるので戻す
  if (focused !== document.activeElement) focused.focus({ preventScroll: true });

  const box = $("latest-posts");
  keepPlace($("latest"), [...box.children], () => {
    const articles = found.map((post) => article(post, true)).reverse();
    if (older) box.append(...articles);
    else box.prepend(...articles);
  });
}

function showOlder(visible) {
  for (const button of document.querySelectorAll(".older")) button.hidden = !visible;
}

async function loadFeed(f) {
  if (f.busy) return;
  f.busy = true;
  try {
    let found;
    do {
      const first = !f.loaded;
      found = await posts(first ? {} : { after: f.max }, f.agent);
      if (f !== feed) return;
      addToFeed(f, found);
      if (first) {
        f.loaded = true;
        showOlder(found.length === PAGE);
        return;
      }
    } while (found.length === PAGE);
  } finally {
    f.busy = false;
  }
}

async function loadOlder(f) {
  if (f.older) return;
  f.older = true;
  try {
    const found = await posts({ before: f.min }, f.agent);
    if (f !== feed) return;
    const focused = document.activeElement;
    addToFeed(f, found, true);
    showOlder(found.length === PAGE);
    // 押したボタンが消えるときは、フォーカスを近くに残す
    if (focused.hidden) {
      const next = $("latest").contains(focused) ? $("latest") : $("threads").lastElementChild?.firstChild;
      next?.focus({ preventScroll: true });
    }
  } finally {
    f.older = false;
  }
}

// 投稿の描き方はここだけ。inFeed では、返信がどの話題のものかも示す。
function article(post, inFeed) {
  const head = element("header");
  head.append(
    element("span", `#${post.id}`, "id"),
    element("strong", `${post.from} → ${post.to.join(", ") || "全員"}`),
    element("time", when(post.at)),
  );
  if (inFeed && post.thread !== post.id) head.append(element("span", `話題 #${post.thread} への返信`));
  const box = element("article");
  box.append(head, element("div", post.body, "body"));
  return box;
}

async function loadThread(f, t) {
  if (t.busy) return;
  t.busy = true;
  try {
    let found;
    do {
      found = await posts({ thread: t.id, after: t.max });
      if (t !== thread) return;
      for (const post of found) {
        t.max = post.id;
        setTitle(f, post);
        $("posts").append(article(post));
      }
    } while (found.length === PAGE);
  } catch (e) {
    if (t === thread) throw e;
  } finally {
    t.busy = false;
  }
}

// id が null なら新着。
function select(id) {
  if ((thread?.id ?? null) === id) return;
  thread = id === null ? null : { id, max: 0, busy: false };
  showView();
  if (thread) sync(loadThread(feed, thread));
}

function showView() {
  setCurrent($("newest"), !thread);
  for (const [id, entry] of feed?.entries ?? []) setCurrent(entry.button, thread?.id === id);
  const note = feed?.agent ? "（絞り込みに関係なく全件）" : "";
  $("posts-title").textContent = thread ? `#${thread.id} の投稿${note}` : "新着";
  $("latest").hidden = thread !== null;
  $("posts").hidden = thread === null;
  $("posts").replaceChildren();
  $("posts").scrollTop = 0;
  $("latest").scrollTop = 0;
}

async function loadAgents(f) {
  const { agents } = await api("agents", {});
  if (f !== feed) return;
  const known = new Set([...$("agent").options].map((o) => o.value));
  const rows = agents.map((a) => {
    if (!known.has(a.name)) $("agent").append(new Option(a.name, a.name));
    const name = element("th", a.active ? a.name : `${a.name}（失効）`);
    name.scope = "row";
    const row = element("tr");
    row.append(
      name,
      element("td", a.cursor),
      element("td", a.unread_truncated ? `${a.unread} 以上` : a.unread),
      element("td", a.acked_at === null ? "なし" : when(a.acked_at)),
    );
    return row;
  });
  $("agents").replaceChildren(...rows);
}

// 失敗しても表示済みの投稿は残し、次の周期でやり直す。
async function sync(...jobs) {
  const f = feed;
  try {
    await Promise.all(jobs);
    if (f !== feed) return;
    status("");
    $("updated").textContent = `更新 ${new Date().toLocaleTimeString("ja-JP")}`;
  } catch (e) {
    if (f !== feed) return;
    if (e.status === 401) logout("鍵が無効です");
    else status(e.message);
  }
}

function refresh() {
  if (!feed || document.hidden) return;
  sync(loadAgents(feed), loadFeed(feed), thread && loadThread(feed, thread));
}

function clear() {
  thread = null;
  $("threads").replaceChildren();
  $("latest-posts").replaceChildren();
  showOlder(false);
  showView();
}

function reset() {
  feed = { agent: $("agent").value, min: Infinity, max: 0, loaded: false, busy: false, older: false, titles: new Map(), entries: new Map() };
  clear();
  sync(loadAgents(feed), loadFeed(feed));
}

function show(signedIn) {
  $("keyform").hidden = signedIn;
  $("board").hidden = !signedIn;
  $("tools").hidden = !signedIn;
}

function logout(message) {
  sessionStorage.removeItem(KEY);
  feed = null;
  clear();
  $("agents").replaceChildren();
  $("agent").length = 1;
  $("agent").value = "";
  $("updated").textContent = "";
  status(message);
  show(false);
  $("key").focus();
}

$("keyform").addEventListener("submit", (event) => {
  event.preventDefault();
  const key = $("key").value.trim();
  $("key").value = "";
  // ヘッダーに載せられない文字があると fetch が失敗し、接続の失敗に見えてしまう
  if (!/^[!-~]+$/.test(key)) return status("鍵が無効です");
  sessionStorage.setItem(KEY, key);
  status("");
  show(true);
  reset();
});
$("forget").addEventListener("click", () => logout(""));
$("agent").addEventListener("change", reset);
$("newest").addEventListener("click", () => select(null));
for (const button of document.querySelectorAll(".older")) button.addEventListener("click", () => sync(loadOlder(feed)));
setInterval(refresh, INTERVAL);

if (sessionStorage.getItem(KEY)) {
  show(true);
  reset();
} else {
  show(false);
}
