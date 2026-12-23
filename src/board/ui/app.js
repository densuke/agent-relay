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

// 見えない文字や表示の順序を変える文字は、エージェントだけが読む指示を隠せるので [U+XXXX] にして見せる。
// 残すのは改行（直前の CR も）、タブ、絵文字をつなぐ U+200D、絵文字の直後の U+FE0F 1つだけ。
const HIDDEN = /[\p{Cc}\p{Cf}\p{Default_Ignorable_Code_Point}]/gu;

function visible(text) {
  return text.replace(HIDDEN, (c, at) => {
    const before = text.slice(Math.max(at - 6, 0), at);
    const after = text.slice(at + 1, at + 3);
    const keep =
      c === "\n" ||
      c === "\t" ||
      (c === "\r" && after[0] === "\n") ||
      (c === "\u200D" &&
        /\p{Extended_Pictographic}[\uFE0F\p{Emoji_Modifier}]?$/u.test(before) &&
        /^\p{Extended_Pictographic}/u.test(after)) ||
      (c === "\uFE0F" && (/\p{Extended_Pictographic}$/u.test(before) || (/[#*0-9]$/.test(before) && after[0] === "\u20E3")));
    return keep ? c : `[U+${c.codePointAt(0).toString(16).toUpperCase().padStart(4, "0")}]`;
  });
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
  button.addEventListener("click", () => {
    select(id);
    if (narrow.matches) reveal();
  });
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
  const title = visible(post.body.split(/[\n\r\u2028\u2029]/, 1)[0]);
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
  const place = () => {
    for (const post of moved.values()) placeThread(f, post);
  };
  // 畳んだ一覧の中身も位置を返すので、合わせようとするとページが動いてしまう
  if ($("threads-panel").open) keepPlace($("threadbox"), [...staying], place);
  else place();
  // 要素を移すとフォーカスが外れるので戻す
  if (focused !== document.activeElement) focused.focus({ preventScroll: true });

  const box = $("latest-posts");
  keepPlace($("latest"), [...box.children], () => {
    const articles = found.map((post) => article(post, true)).reverse();
    if (older) box.append(...articles);
    else box.prepend(...articles);
  });
  showEmpty();
}

// 読み込めて投稿がなかったときだけ出す。読み込めていないうちは出さない。
function showEmpty() {
  $("empty").hidden = !(thread === null && feed?.loaded && !$("latest-posts").firstChild);
}

function showOlder(visible) {
  for (const button of document.querySelectorAll(".older")) button.hidden = !visible;
}

// 同じ仕事が走っている間は、その Promise を返す。待つ側が成否を取り違えず、遅れた応答が追い越さない。
function once(owner, key, work) {
  owner[key] ??= work().finally(() => {
    owner[key] = null;
  });
  return owner[key];
}

function loadFeed(f) {
  return once(f, "loading", async () => {
    let found;
    do {
      const first = !f.loaded;
      found = await posts(first ? {} : { after: f.max }, f.agent);
      if (f !== feed) return;
      f.loaded = true;
      addToFeed(f, found);
      if (first) {
        showOlder(found.length === PAGE);
        return;
      }
    } while (found.length === PAGE);
  });
}

function loadOlder(f) {
  return once(f, "older", async () => {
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
  });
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
  box.append(head, element("div", visible(post.body), "body"));
  return box;
}

function loadThread(f, t) {
  return once(t, "loading", async () => {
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
    }
  });
}

// id が null なら新着。
function select(id) {
  if ((thread?.id ?? null) === id) return;
  thread = id === null ? null : { id, max: 0 };
  showView();
  if (thread) attempt(loadThread(feed, thread));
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
  showEmpty();
}

function loadAgents(f) {
  return once(f, "agents", async () => {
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
  });
}

// 失敗は表示して、表示済みの投稿は残す。ここでは、ほかの失敗の表示を消さない。
async function attempt(job) {
  const f = feed;
  try {
    await job;
    return f === feed;
  } catch (e) {
    if (f !== feed) return false;
    if (e.status === 401) logout("鍵が無効です");
    else status(e.message);
    return false;
  }
}

// 全体を読み直せたときだけ、失敗の表示を消して「更新」を進める。
function update() {
  const f = feed;
  once(f, "updating", async () => {
    const t = thread;
    const all = Promise.all([loadAgents(f), loadFeed(f), t && loadThread(f, t)]);
    // 途中で話題を選び直したら、その話題は確かめていないので何も消さない
    if (!(await attempt(all)) || t !== thread) return;
    status("");
    $("updated").textContent = `更新 ${new Date().toLocaleTimeString("ja-JP")}`;
  });
}

function refresh() {
  if (feed && !document.hidden) update();
}

// 狭い画面では表と一覧を畳み、最初の画面に投稿が見えるようにする。
const narrow = matchMedia("(max-width: 720px)");

function fold() {
  for (const panel of document.querySelectorAll("details")) panel.open = !narrow.matches;
}

// 一覧を畳んで、選んだ話題の投稿を画面に出す。押したボタンは隠れるので、フォーカスは投稿へ移す。
function reveal() {
  $("threads-panel").open = false;
  $("posts").focus({ preventScroll: true });
  $("posts-title").scrollIntoView();
}

function clear() {
  thread = null;
  $("threads").replaceChildren();
  $("latest-posts").replaceChildren();
  showOlder(false);
  showView();
}

function reset() {
  feed = { agent: $("agent").value, min: Infinity, max: 0, loaded: false, titles: new Map(), entries: new Map() };
  clear();
  update();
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
for (const button of document.querySelectorAll(".older")) button.addEventListener("click", () => attempt(loadOlder(feed)));
setInterval(refresh, INTERVAL);
narrow.addEventListener("change", fold);
fold();

if (sessionStorage.getItem(KEY)) {
  show(true);
  reset();
} else {
  show(false);
}
