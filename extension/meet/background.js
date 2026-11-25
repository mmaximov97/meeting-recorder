// Пересылает состояния со страницы Meet в MeetRec. MeetRec Chrome запускает
// сам по манифесту хоста, который MeetRec кладёт при старте (см.
// `meet_names.rs`, register_host). Открытый порт держит этот service worker
// живым, пока идёт звонок.

const ХОСТ = "net.meetrec.meet";
// Не стучаться к несуществующему хосту на каждую смену говорящего.
const ПОВТОР_МС = 10_000;
const ОЧЕРЕДЬ_МАКС = 200;

let порт = null;
let последняяПопытка = 0;
let ошибка = null;
let отправлено = 0;
const очередь = [];

function подключить() {
  const сейчас = Date.now();
  if (порт || сейчас - последняяПопытка < ПОВТОР_МС) return;
  последняяПопытка = сейчас;
  try {
    порт = chrome.runtime.connectNative(ХОСТ);
  } catch (e) {
    ошибка = String(e?.message || e);
    порт = null;
    return;
  }
  порт.onDisconnect.addListener(() => {
    ошибка = chrome.runtime.lastError?.message || "MeetRec закрыл соединение";
    порт = null;
  });
  ошибка = null;
}

function слить() {
  подключить();
  while (порт && очередь.length) {
    try {
      порт.postMessage(очередь[0]);
      очередь.shift();
      отправлено += 1;
    } catch (e) {
      ошибка = String(e?.message || e);
      порт = null;
    }
  }
}

chrome.runtime.onMessage.addListener((msg, _sender, reply) => {
  if (msg?.kind === "meetrec-state") {
    очередь.push(msg.state);
    if (очередь.length > ОЧЕРЕДЬ_МАКС) очередь.splice(0, очередь.length - ОЧЕРЕДЬ_МАКС);
    слить();
    return;
  }
  if (msg?.kind === "meetrec-status") {
    reply({ connected: !!порт, error: ошибка, sent: отправлено, queued: очередь.length });
  }
});
