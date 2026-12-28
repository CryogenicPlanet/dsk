const $ = (id) => document.getElementById(id);
$("copy").onclick = async () => {
  await navigator.clipboard.writeText($("cmd").textContent);
  $("copy").textContent = "Copied";
  setTimeout(() => { $("copy").textContent = "Copy"; }, 1500);
};

// Two copies of the same disk. Each square stands for a lot of files.
const COLS = 28, ROWS = 12, FILES = COLS * ROWS;
const fill = (svg) => Array.from({ length: FILES }, (_, i) => {
  const r = document.createElementNS("http://www.w3.org/2000/svg", "rect");
  for (const [k, v] of Object.entries({ x: (i % COLS) * 8, y: Math.floor(i / COLS) * 8, width: 6, height: 6 })) r.setAttribute(k, v);
  svg.append(r);
  return r;
});
const du = fill($("du")), dsk = fill($("dsk"));

// Seconds of real time, from the benchmark, played 30 times faster.
const SPEED = 30;
const FIRST = { du: 193.2, dsk: 41.2 }, AGAIN = { du: 188.3, dsk: 0.027 };
const START = 1, CHANGE = START + FIRST.du / SPEED + 1.6, ASK = CHANGE + 1.2;
const DONE = ASK + AGAIN.du / SPEED, END = DONE + 4;
// Files keep changing while du is on its second read. dsk is asked after each change.
const CHANGES = [[CHANGE, [45, 46, 210]], [ASK + 1.4, [131]], [ASK + 2.8, [262, 263]], [ASK + 4.2, [77]], [ASK + 5.6, [301, 302, 303]]];
const NOTICE = 0.6; // how long a change stays blue before the next answer

const THREADS = 8, SHARE = FILES / THREADS;
const paint = (r, name) => { if (r.getAttribute("class") !== name) r.setAttribute("class", name); };
const say = (el, text) => { if (el.textContent !== text) el.textContent = text; };
const part = (t, from, seconds) => Math.min(1, Math.max(0, ((t - from) * SPEED) / seconds));

const draw = (t) => {
  const again = t >= ASK;
  const total = again ? AGAIN.du : FIRST.du, mine = part(t, again ? ASK : START, total);
  const read = Math.floor(mine * FILES);
  const first = part(t, START, FIRST.dsk), each = Math.floor(first * SHARE);
  const blue = new Set(CHANGES.flatMap(([at, files], i) => (t >= at && t < (i === 0 ? ASK : at + NOTICE) ? files : [])));
  const answers = CHANGES.filter(([at], i) => t >= (i === 0 ? ASK : at + NOTICE)).length;
  du.forEach((r, i) => paint(r, blue.has(i) || (mine < 1 && i < read && i >= read - 3) ? "now" : i < read ? "read" : ""));
  dsk.forEach((r, i) => {
    const at = i % SHARE;
    paint(r, blue.has(i) || (first < 1 && at < each && at >= each - 1) ? "now" : at < each ? "read" : "");
  });
  say($("du-clock"), t < START ? "" : (mine * total).toFixed(1) + " s");
  say($("dsk-clock"), t < START ? "" : answers ? "0.027 s" : (first * FIRST.dsk).toFixed(1) + " s");
  say($("note"), t < START ? "Which files take up the space?"
    : t < CHANGE ? (first < 1 ? "The first time, both read every file. dsk reads many at once." : mine < 1 ? "dsk is done, and never has to read it all again." : "Now both have read every file.")
    : t < ASK ? "Some files change."
    : answers === 1 ? "Ask again. du starts over. dsk reads only what changed."
    : mine < 1 ? `Files keep changing. dsk has answered ${answers} times. du hasn't finished once.`
    : `dsk answered ${answers} times while du read the disk once.`);
};

const still = matchMedia("(prefers-reduced-motion: reduce)").matches;
let time = still ? ASK + 3.6 : 0;
let playing = !still, seen = false, last = 0, frame = 0;
const tick = (now) => {
  time = (time + Math.min(.1, (now - last) / 1000)) % END;
  last = now;
  draw(time);
  frame = requestAnimationFrame(tick);
};
const update = () => {
  cancelAnimationFrame(frame);
  $("pause").textContent = playing ? "Pause" : "Play";
  if (playing && seen) { last = performance.now(); frame = requestAnimationFrame(tick); }
};
$("pause").onclick = () => { playing = !playing; update(); };
new IntersectionObserver(([e]) => { seen = e.isIntersecting; update(); }).observe($("demo"));
draw(time);
