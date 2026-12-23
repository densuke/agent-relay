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

// 上に項目が増えても、見ている位置を動かさない。
function keepPlace(box, change) {
  const top = box.getBoundingClientRect().top;
  const anchor = box.scrollTop > 0 && [...box.querySelectorAll("li")].find((li) => li.getBoundingClientRect().bottom > top);
  const before = anchor && anchor.getBoundingClientRect().top;
  change();
  if (anchor) box.scrollTop += anchor.getBoundingClientRect().top - before;
}

// 話題は id の新しい順。既にある要素は動かさない（キーボードの位置を失わないため）。
function threadButton(f, id) {
  let button = f.buttons.get(id);
  if (button) return button;
  button = element("button");
  button.type = "button";
  button.append(element("span", `#${id}`, "id"), element("bdi", f.titles.get(id) ?? ""));
  button.addEventListener("click", () => select(id));
  if (thread?.id === id) button.setAttribute("aria-current", "true");
  const item = element("li");
  item.dataset.id = id;
  item.append(button);
  const list = $("threads");
  list.insertBefore(item, [...list.children].find((li) => Number(li.dataset.id) < id) ?? null);
  f.buttons.set(id, button);
  return button;
}

function setTitle(f, post) {
  if (post.id !== post.thread) return;
  const title = post.body.split("\n", 1)[0];
  f.titles.set(post.id, title);
  const button = f.buttons.get(post.id);
  if (button) button.lastChild.textContent = title;
}

function addToFeed(f, found) {
  keepPlace($("threadbox"), () => {
    for (const post of found) {
      f.min = Math.min(f.min, post.id);
      f.max = Math.max(f.max, post.id);
      setTitle(f, post);
      threadButton(f, post.thread);
    }
  });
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
        $("older").hidden = found.length < PAGE;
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
    const focused = document.activeElement === $("older");
    addToFeed(f, found);
    $("older").hidden = found.length < PAGE;
    if (focused && $("older").hidden) $("threads").lastElementChild?.firstChild.focus();
  } finally {
    f.older = false;
  }
}

function article(post) {
  const head = element("header");
  head.append(
    element("span", `#${post.id}`, "id"),
    element("strong", `${post.from} → ${post.to.join(", ") || "全員"}`),
    element("time", when(post.at)),
  );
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

function select(id) {
  if (thread?.id === id) return;
  thread = { id, max: 0, busy: false };
  for (const [other, button] of feed.buttons) {
    if (other === id) button.setAttribute("aria-current", "true");
    else button.removeAttribute("aria-current");
  }
  clearPosts(`#${id} の投稿`);
  sync(loadThread(feed, thread));
}

function clearPosts(title) {
  $("posts-title").textContent = title;
  $("posts").replaceChildren();
  $("posts").scrollTop = 0;
  $("empty").hidden = thread !== null;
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
  $("older").hidden = true;
  clearPosts("投稿");
}

function reset() {
  clear();
  feed = { agent: $("agent").value, min: Infinity, max: 0, loaded: false, busy: false, older: false, titles: new Map(), buttons: new Map() };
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
$("older").addEventListener("click", () => sync(loadOlder(feed)));
setInterval(refresh, INTERVAL);

if (sessionStorage.getItem(KEY)) {
  show(true);
  reset();
} else {
  show(false);
}
