// Кто сейчас говорит в Google Meet — по подсветке плиток на странице звонка —
// и включён ли свой микрофон. Шлёт MeetRec (через background.js) состояние
// «говорят такие-то, микрофон выключен» при каждой смене и раз в 5 с без
// смены: по разрыву пульса MeetRec понимает, что вкладку закрыли (см.
// `meet_names.rs`, MAX_GAP_MS).
//
// У Google нет описанного способа это узнать, поэтому всё держится на
// разметке страницы. Она меняется, и тогда чинить нужно только SEL ниже.
// Значения взяты у проектов, которые проверяли их на живых звонках в ноябре
// 2026; окошко расширения показывает, что видно сейчас, — так проверяется
// любой звонок за минуту.
const SEL = {
  // Плитка участника; один человек бывает в двух плитках (камера и экран).
  tile: "[data-participant-id]",
  // Имя внутри плитки. В тех же span лежат слова-иконки («devices»,
  // «more_vert») — они отсекаются в имя_плитки().
  name: "span.notranslate",
  // Индикатор звука на плитке: этот класс у него, пока человек молчит.
  level: '[jsname="QgSmzd"]',
  levelSilentClass: "gjg47c",
  // Своя плитка.
  self: "[data-self-name]",
  // Кнопки микрофона и камеры на панели звонка: data-is-muted="true", пока
  // выключено. Какая из них микрофон — решает микрофон().
  muteButton: "button[data-is-muted]",
};

const ОПРОС_МС = 250;
// Подсветка мигает в такт слогам: «говорит», пока мигала последние 700 мс.
const ДЕРЖАТЬ_МС = 700;
const ПУЛЬС_МС = 5000;

const говорилВ = new Map(); // pid → когда последний раз светился
let последнее = { подпись: null, t: 0 };
let живо = true;

function кодВстречи() {
  const m = location.pathname.match(/^\/([a-z]{3}-[a-z]{4}-[a-z]{3})(?:$|[/?#])/);
  return m ? m[1] : null;
}

function видна(el) {
  const r = el.getBoundingClientRect();
  return r.width > 0 && r.height > 0;
}

function имя_плитки(tile) {
  for (const span of tile.querySelectorAll(SEL.name)) {
    const скрыт = span.closest('[aria-hidden="true"]');
    if (скрыт && tile.contains(скрыт)) continue;
    const текст = span.textContent.trim();
    // Слова-иконки Material — латиница в нижнем регистре через подчёркивание.
    if (!текст || /^[a-z_]+$/.test(текст)) continue;
    return текст;
  }
  return "";
}

function светится(tile) {
  const level = tile.querySelector(SEL.level);
  return !!level && !level.classList.contains(SEL.levelSilentClass);
}

// Участники на экране: pid → { pid, name, self, speaking, hasLevel }.
function участники() {
  const сейчас = Date.now();
  const все = new Map();
  for (const tile of document.querySelectorAll(SEL.tile)) {
    if (!видна(tile)) continue;
    const pid = tile.getAttribute("data-participant-id");
    if (!pid) continue;
    const у = все.get(pid) || { pid, name: "", self: false, speaking: false, hasLevel: false };
    у.name = у.name || имя_плитки(tile);
    у.self = у.self || !!tile.querySelector(SEL.self);
    у.hasLevel = у.hasLevel || !!tile.querySelector(SEL.level);
    if (светится(tile)) говорилВ.set(pid, сейчас);
    все.set(pid, у);
  }
  for (const у of все.values()) {
    у.speaking = сейчас - (говорилВ.get(у.pid) || 0) <= ДЕРЖАТЬ_МС;
  }
  return все;
}

// Свой микрофон в звонке: "on", "off" или null, если кнопку не найти — тогда
// MeetRec ничего из расшифровки не убирает. Микрофонная кнопка подписана
// словом «микрофон»; при подписи на другом языке — помечена data-mute-button
// или стоит первой из двух (вторая — камера).
function микрофон() {
  const кнопки = [...document.querySelectorAll(SEL.muteButton)].filter(видна);
  const подпись = (к) => `${к.getAttribute("aria-label") || ""} ${к.getAttribute("data-tooltip") || ""}`;
  const кнопка =
    кнопки.find((к) => /microphone|микрофон/i.test(подпись(к))) ||
    кнопки.find((к) => к.hasAttribute("data-mute-button")) ||
    (кнопки.length === 2 ? кнопки[0] : null);
  const выключен = кнопка?.getAttribute("data-is-muted");
  return выключен === "true" ? "off" : выключен === "false" ? "on" : null;
}

function отправить(состояние) {
  try {
    chrome.runtime.sendMessage({ kind: "meetrec-state", state: состояние }).catch(() => {});
  } catch {
    // Расширение перезагрузили или удалили — эта копия скрипта больше не нужна.
    живо = false;
  }
}

function шаг() {
  if (!живо) return;
  const встреча = кодВстречи();
  const все = встреча ? участники() : new Map();
  const говорят = [...все.values()]
    .filter((у) => у.speaking && у.name)
    .map((у) => ({ pid: у.pid, name: у.name, self: у.self }))
    .sort((a, b) => a.pid.localeCompare(b.pid));

  // Вне звонка (главная Meet, зал ожидания) молчим. Вышли из звонка — одно
  // пустое состояние, чтобы последнее «говорит Иван» не тянулось.
  if (!встреча || все.size === 0) {
    if (последнее.говорили && последнее.встреча) {
      отправить({ type: "state", t: Date.now(), meeting: последнее.встреча, speaking: [] });
    }
    последнее = { подпись: null, t: 0 };
    return;
  }

  const мик = микрофон();
  const подпись = JSON.stringify([говорят.map((г) => г.pid), мик]);
  const t = Date.now();
  if (подпись !== последнее.подпись || t - последнее.t >= ПУЛЬС_МС) {
    отправить({ type: "state", t, meeting: встреча, speaking: говорят, mic: мик });
    последнее = { подпись, t, встреча, говорили: говорят.length > 0 };
  }
}

const таймер = setInterval(() => {
  if (!живо) return clearInterval(таймер);
  шаг();
}, ОПРОС_МС);

// Окошко расширения спрашивает, что видно сейчас.
chrome.runtime.onMessage.addListener((msg, _sender, reply) => {
  if (msg?.kind !== "meetrec-diag") return;
  const все = кодВстречи() ? участники() : new Map();
  reply({
    meeting: кодВстречи(),
    mic: кодВстречи() ? микрофон() : null,
    participants: [...все.values()].map((у) => ({
      name: у.name,
      self: у.self,
      speaking: у.speaking,
      hasLevel: у.hasLevel,
    })),
  });
});
