// Окошко расширения: установлен ли MeetRec и что расширение видит в звонке
// прямо сейчас. Второе — главная проверка: если Meet поменял страницу, здесь
// сразу видно, что «говорит» никто не загорается.

const $ = (id) => document.getElementById(id);

function строка(id, вид, текст, подсказка) {
  $(id).className = "row " + вид;
  $(id + "-text").textContent = текст;
  $(id + "-hint").hidden = !подсказка;
  $(id + "-hint").textContent = подсказка || "";
}

function проверитьMeetRec() {
  chrome.runtime.sendNativeMessage("net.meetrec.meet", { type: "hello" }, (ответ) => {
    if (chrome.runtime.lastError || !ответ?.ok) {
      строка(
        "app",
        "warn",
        "MeetRec не отвечает",
        "Запустите MeetRec хотя бы раз: при старте он прописывается в браузере. " +
          (chrome.runtime.lastError?.message || ""),
      );
      return;
    }
    строка("app", "ok", "MeetRec подключён");
  });
}

function показатьМикрофон(мик) {
  if (мик === "on") строка("mic", "ok", "Ваш микрофон в Meet включён");
  else if (мик === "off")
    строка("mic", "ok", "Ваш микрофон в Meet выключен", "Что микрофон ноутбука слышит сейчас, в расшифровку не попадёт.");
  else
    строка(
      "mic",
      "warn",
      "Не вижу кнопку микрофона",
      "Meet поменял страницу: сказанное при выключенном микрофоне останется в расшифровке.",
    );
}

function показатьЗвонок(диагностика) {
  if (!диагностика?.meeting) {
    строка("meet", "", "Откройте вкладку со звонком Google Meet и нажмите на значок снова.");
    $("people").hidden = true;
    $("mic").hidden = true;
    return;
  }
  $("mic").hidden = false;
  показатьМикрофон(диагностика.mic);
  const люди = диагностика.participants;
  if (!люди.length) {
    строка("meet", "warn", `Звонок ${диагностика.meeting}: не вижу участников`, "Если вы уже в звонке, Meet поменял страницу — имён не будет.");
  } else if (!люди.some((у) => у.hasLevel)) {
    строка("meet", "warn", `Звонок ${диагностика.meeting}: не вижу, кто говорит`, "Meet поменял страницу — имён не будет.");
  } else {
    строка("meet", "ok", `Звонок ${диагностика.meeting}`, "Когда кто-то говорит, рядом с ним загорается «говорит».");
  }
  const ul = $("people");
  ul.replaceChildren(
    ...люди.map((у) => {
      const li = document.createElement("li");
      const имя = document.createElement("span");
      имя.textContent = (у.name || "без имени") + (у.self ? " (вы)" : "");
      if (у.self) имя.className = "me";
      const статус = document.createElement("span");
      статус.textContent = у.speaking ? "говорит" : "";
      статус.className = "talk";
      li.append(имя, статус);
      return li;
    }),
  );
  ul.hidden = !люди.length;
}

async function опросВкладки() {
  const [вкладка] = await chrome.tabs.query({ active: true, currentWindow: true });
  if (!вкладка?.id) return показатьЗвонок(null);
  chrome.tabs.sendMessage(вкладка.id, { kind: "meetrec-diag" }, (ответ) => {
    if (chrome.runtime.lastError) return показатьЗвонок(null);
    показатьЗвонок(ответ);
  });
}

проверитьMeetRec();
опросВкладки();
setInterval(опросВкладки, 300);
