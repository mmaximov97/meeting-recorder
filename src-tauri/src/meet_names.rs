//! Имена собеседников из Google Meet.
//!
//! Шлюз различает голоса на дорожке собеседников (`SPEAKER_00`, `SPEAKER_01`),
//! но не знает, кто это. Google Meet знает: он подсвечивает плитку того, кто
//! сейчас говорит. Расширение для Chrome (`extension/meet/`) читает эту
//! подсветку со страницы звонка и шлёт сюда, кто говорил и когда. После записи
//! расшифровка сопоставляет: голос, который звучал, пока Meet подсвечивал
//! Ивана, — это Иван. Так же делает Granola; бот в звонок не заходит.
//!
//! Путь событий: страница Meet → расширение → Chrome запускает MeetRec как
//! native messaging host (тот же исполняемый файл с аргументом
//! `chrome-extension://…`, см. [`is_host_invocation`]) → строки JSON в
//! `<каталог приложения>/meet/<дата>.jsonl`. Ни сетевого порта, ни сервера:
//! Chrome сам пускает к хосту только расширение из `allowed_origins`.
//! Запущено ли окно MeetRec, неважно — события просто копятся в файле.
//!
//! Связь с записью — по часам: в `.meta.json` лежит, когда запись кончилась
//! (`ended_ms`), длина WAV даёт начало. События хранятся 30 дней, поэтому и
//! повторная расшифровка недавней записи получает имена.
//!
//! Имя ставится только при явном перевесе (см. [`assign_names`]). Сомнение —
//! прежнее «Собеседники (N)»: неверное имя в расшифровке хуже безымянного.
//!
//! Тем же путём расширение сообщает, включён ли свой микрофон в Meet. Пока он
//! выключен, в звонок ничего не уходит, а микрофон ноутбука всё равно пишет —
//! и без наушников слышит собеседников из динамиков. Такие реплики из дорожки
//! микрофона убираются (см. [`drop_muted`]).

use crate::transcribe::TrackResult;
use chrono::{Duration as ChronoDuration, Local, TimeZone};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};

/// Имя хоста для `chrome.runtime.connectNative` в расширении.
pub const HOST_NAME: &str = "net.meetrec.meet";

/// ID расширения из `extension/meet/manifest.json`: его задаёт поле `key`, так
/// что у распакованного расширения ID одинаков на любой машине. Только этому
/// ID Chrome разрешит запускать хост.
pub const EXTENSION_ID: &str = "fbcbgcpadmfmbfdellgdplpnmkjlhfph";

/// Идентификатор приложения из `tauri.conf.json`: каталог данных хоста должен
/// совпасть с каталогом окна, а у хоста нет `AppHandle`, чтобы спросить Tauri.
/// Тест [`tests::идентификатор_совпадает_с_tauri_conf`] следит за расхождением.
const APP_IDENTIFIER: &str = "net.meetrec.app";

/// Предел одного сообщения от расширения. Обычное — сотня байт.
const MAX_MESSAGE: usize = 64 * 1024;

/// Сколько дней хранить события.
const KEEP_DAYS: i64 = 30;

/// Расширение шлёт состояние при каждой смене говорящих и раз в 5 с без смены.
/// Разрыв больше этого — вкладку закрыли или расширение умерло; последнее
/// состояние тогда тянется не до следующего, а на [`TAIL_MS`].
const MAX_GAP_MS: i64 = 6_500;
const TAIL_MS: i64 = 1_000;

/// Подсветка в Meet запаздывает за голосом на доли секунды и гаснет с
/// задержкой; интервалы расширяются на столько с обеих сторон.
const PAD_SEC: f64 = 0.5;

/// Имя ставится, если его подсветка покрывает не меньше половины времени
/// голоса и вдвое больше, чем у следующего кандидата.
const MIN_SHARE: f64 = 0.5;
const MARGIN: f64 = 2.0;

/// Реплика без конца считается до начала следующей, но не длиннее этого.
const MAX_SEGMENT_SEC: f64 = 30.0;

/// Реплика микрофона убирается, только если свой микрофон в Meet был выключен
/// и за столько секунд до её начала, и через столько после конца. Часы записи
/// и событий сшиты с точностью до долей секунды, расширение смотрит на кнопку
/// раз в 250 мс, границы реплик у Whisper тоже неточны. А «да», сказанное
/// сразу после включения микрофона, терять нельзя.
const MUTED_GRACE_SEC: f64 = 1.5;

/// Кто говорит в Meet в момент `t`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct State {
    /// Миллисекунды Unix-времени, часы этого же компьютера.
    pub t: i64,
    /// Код встречи из адреса: `abc-defg-hij`.
    pub meeting: String,
    pub speaking: Vec<Speaker>,
    /// Свой микрофон в Meet: `"on"` или `"off"`. Нет — расширение старое или
    /// не нашло кнопку микрофона, и про него ничего не известно.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic: Option<String>,
}

impl State {
    fn mic_off(&self) -> Option<bool> {
        match self.mic.as_deref() {
            Some("off") => Some(true),
            Some("on") => Some(false),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Speaker {
    /// `data-participant-id` плитки: имя может совпасть у двоих, ID — нет.
    pub pid: String,
    pub name: String,
    /// Своя плитка. Свой голос пишется дорожкой микрофона, а не системной,
    /// поэтому собеседником он не бывает.
    #[serde(rename = "self", default)]
    pub is_self: bool,
}

/// Отрезок времени записи (секунды от её начала), когда Meet подсвечивал `name`.
#[derive(Debug, Clone, PartialEq)]
pub struct Interval {
    pub name: String,
    pub from: f64,
    pub to: f64,
}

// ---- хост ------------------------------------------------------------------

/// Запущены ли мы Chrome'ом как native messaging host. Chrome передаёт первым
/// аргументом origin расширения: `chrome-extension://<id>/`.
pub fn is_host_invocation(args: &[String]) -> bool {
    args.iter().skip(1).any(|a| a.starts_with("chrome-extension://"))
}

/// Каталог событий. Тот же, что `app_config_dir()` у окна (там и `config.json`).
pub fn events_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")?;
        Some(PathBuf::from(home).join("Library/Application Support").join(APP_IDENTIFIER).join("meet"))
    }
    #[cfg(target_os = "windows")]
    {
        let appdata = std::env::var_os("APPDATA")?;
        Some(PathBuf::from(appdata).join(APP_IDENTIFIER).join("meet"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

/// Режим хоста: читать сообщения расширения из stdin, пока Chrome не закроет
/// канал. Окна, трея и захвата звука здесь нет — `main` уходит сюда раньше,
/// чем поднимает Tauri.
pub fn run_host() {
    let Some(dir) = events_dir() else {
        eprintln!("meetrec host: не найден каталог данных");
        return;
    };
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    loop {
        let message = match read_message(&mut input) {
            Ok(Some(m)) => m,
            Ok(None) => return,
            Err(e) => {
                eprintln!("meetrec host: {e}");
                return;
            }
        };
        match handle(&message, Local::now().timestamp_millis()) {
            Handled::Reply(reply) => {
                if write_message(&mut output, &reply).is_err() {
                    return;
                }
            }
            Handled::Store(state) => {
                if let Err(e) = append(&dir, &state) {
                    eprintln!("meetrec host: {e}");
                }
            }
            Handled::Ignore => {}
        }
    }
}

/// Сообщение native messaging: длина (u32, порядок байт машины) и JSON.
/// `None` — Chrome закрыл канал.
fn read_message(r: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_ne_bytes(len) as usize;
    if n > MAX_MESSAGE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("сообщение {n} байт")));
    }
    let mut buf = vec![0; n];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

fn write_message(w: &mut impl Write, value: &serde_json::Value) -> io::Result<()> {
    let body = serde_json::to_vec(value)?;
    w.write_all(&(body.len() as u32).to_ne_bytes())?;
    w.write_all(&body)?;
    w.flush()
}

#[derive(Debug, PartialEq)]
enum Handled {
    Reply(serde_json::Value),
    Store(State),
    Ignore,
}

/// Разбор одного сообщения. `hello` — расширение проверяет, что MeetRec
/// установлен (окошко расширения пишет «MeetRec подключён»). `state` —
/// сохранить, если похоже на правду.
fn handle(message: &[u8], now_ms: i64) -> Handled {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(message) else {
        return Handled::Ignore;
    };
    match value.get("type").and_then(|t| t.as_str()) {
        Some("hello") => Handled::Reply(serde_json::json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
        })),
        Some("state") => match serde_json::from_value::<State>(value) {
            Ok(state) => match sanitize(state, now_ms) {
                Some(s) => Handled::Store(s),
                None => Handled::Ignore,
            },
            Err(_) => Handled::Ignore,
        },
        _ => Handled::Ignore,
    }
}

/// Отсеять мусор: время далеко от наших часов, гигантские поля, пустые имена.
/// Имя чистится от управляющих символов и лишних пробелов — оно попадёт в
/// расшифровку.
fn sanitize(mut state: State, now_ms: i64) -> Option<State> {
    if (state.t - now_ms).abs() > 10 * 60 * 1000 {
        return None;
    }
    if state.meeting.is_empty() || state.meeting.len() > 64 || state.speaking.len() > 100 {
        return None;
    }
    state.speaking.retain_mut(|s| {
        s.name = clean_name(&s.name);
        !s.name.is_empty() && !s.pid.is_empty() && s.pid.len() <= 256
    });
    if state.mic_off().is_none() {
        state.mic = None;
    }
    Some(state)
}

fn clean_name(raw: &str) -> String {
    let no_control: String = raw.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    no_control.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect()
}

fn file_for(dir: &Path, t: i64) -> PathBuf {
    let date = Local.timestamp_millis_opt(t).single().unwrap_or_else(Local::now);
    dir.join(format!("{}.jsonl", date.format("%Y-%m-%d")))
}

/// Сколько последнее состояние считается свежим для [`call_in_progress`]: три
/// пульса расширения (раз в 5 с, см. `meet.js`), чтобы один-два потерянных
/// не обрывали звонок.
const CALL_FRESH_MS: i64 = 15_000;

/// Идёт ли сейчас звонок в Google Meet, который видит расширение.
///
/// Пока вкладка в звонке, расширение пишет состояние хотя бы раз в 5 с; после
/// выхода — одно пустое и тишина. Поэтому «звонок идёт» = последнее событие
/// свежее [`CALL_FRESH_MS`]. Читается только хвост файла: детектор спрашивает
/// это раз в 2 с.
pub fn call_in_progress(dir: &Path, now_ms: i64) -> bool {
    let mut files = vec![file_for(dir, now_ms)];
    let before = file_for(dir, now_ms - CALL_FRESH_MS);
    if before != files[0] {
        files.push(before); // полночь: последнее событие могло остаться во вчерашнем
    }
    files.iter().any(|path| last_state_t(path).is_some_and(|t| (now_ms - t).abs() <= CALL_FRESH_MS))
}

/// Время последнего состояния в файле событий — по последним 4 КБ.
fn last_state_t(path: &Path) -> Option<i64> {
    use std::io::{Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(4096))).ok()?;
    let mut tail = Vec::new();
    f.read_to_end(&mut tail).ok()?;
    String::from_utf8_lossy(&tail)
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str::<State>(line).ok())
        .map(|s| s.t)
}

fn append(dir: &Path, state: &State) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut line = serde_json::to_string(state)?;
    line.push('\n');
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(file_for(dir, state.t))?;
    f.write_all(line.as_bytes())
}

// ---- регистрация хоста в браузерах ------------------------------------------

/// Каталоги профилей Chromium-браузеров на macOS (от `~/Library/Application
/// Support`). Манифест кладётся только тем, что установлены.
#[cfg(target_os = "macos")]
const MAC_BROWSERS: &[&str] = &[
    "Google/Chrome",
    "Google/Chrome Beta",
    "Chromium",
    "Microsoft Edge",
    "BraveSoftware/Brave-Browser",
    "Arc/User Data",
    "Vivaldi",
    "Yandex/YandexBrowser",
];

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn host_manifest(exe: &Path) -> String {
    let manifest = serde_json::json!({
        "name": HOST_NAME,
        "description": "MeetRec: имена собеседников из Google Meet",
        "path": exe,
        "type": "stdio",
        "allowed_origins": [format!("chrome-extension://{EXTENSION_ID}/")],
    });
    serde_json::to_string_pretty(&manifest).unwrap_or_default()
}

/// Прописать MeetRec хостом во всех установленных Chromium-браузерах и
/// убрать события старше [`KEEP_DAYS`]. Зовётся при каждом старте: путь к
/// приложению мог смениться (перенесли, обновили). Возвращает браузеры, где
/// манифест лежит.
///
/// Только macOS: на Windows хост регистрируется через реестр, а Chrome
/// запускает его через `cmd.exe` — это не проверено, поэтому пока не включено.
#[cfg(target_os = "macos")]
pub fn register_host() -> Result<Vec<String>, String> {
    let exe = std::env::current_exe().and_then(|p| p.canonicalize()).map_err(|e| e.to_string())?;
    let home = std::env::var_os("HOME").ok_or("нет $HOME")?;
    let support = PathBuf::from(home).join("Library/Application Support");
    let manifest = host_manifest(&exe);
    let mut registered = Vec::new();
    for browser in MAC_BROWSERS {
        let base = support.join(browser);
        if !base.is_dir() {
            continue;
        }
        let dir = base.join("NativeMessagingHosts");
        let path = dir.join(format!("{HOST_NAME}.json"));
        if std::fs::read_to_string(&path).ok().as_deref() != Some(manifest.as_str()) {
            std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            std::fs::write(&path, &manifest).map_err(|e| format!("{}: {e}", path.display()))?;
        }
        registered.push((*browser).to_string());
    }
    if let Some(dir) = events_dir() {
        prune(&dir, Local::now().date_naive());
    }
    Ok(registered)
}

/// Удалить файлы событий старше [`KEEP_DAYS`]. Имена чужого вида не трогает.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn prune(dir: &Path, today: chrono::NaiveDate) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.filter_map(Result::ok) {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(date) = name.strip_suffix(".jsonl") else { continue };
        let Ok(date) = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d") else { continue };
        if (today - date).num_days() > KEEP_DAYS {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

// ---- от событий к именам ----------------------------------------------------

/// Состояния из файлов за дни записи, попавшие в её окно (плюс 10 с до начала:
/// состояние, выставленное перед началом, действует и в первые секунды).
pub fn load_states(dir: &Path, start_ms: i64, end_ms: i64) -> Vec<State> {
    let from = start_ms - 10_000;
    let (Some(first), Some(last)) =
        (Local.timestamp_millis_opt(from).single(), Local.timestamp_millis_opt(end_ms).single())
    else {
        return Vec::new();
    };
    let mut states = Vec::new();
    let mut day = first.date_naive();
    while day <= last.date_naive() {
        let path = dir.join(format!("{}.jsonl", day.format("%Y-%m-%d")));
        if let Ok(f) = std::fs::File::open(&path) {
            for line in io::BufReader::new(f).lines().map_while(Result::ok) {
                if let Ok(s) = serde_json::from_str::<State>(&line) {
                    if s.t >= from && s.t <= end_ms {
                        states.push(s);
                    }
                }
            }
        }
        day += ChronoDuration::days(1);
    }
    states
}

/// Сколько длится каждое состояние, в секундах от начала записи.
///
/// Состояние действует до следующего состояния той же встречи; если следующее
/// пришло позже [`MAX_GAP_MS`] (или его нет), — только [`TAIL_MS`]. Всё
/// обрезается окном записи.
fn timeline(states: &[State], start_ms: i64, len_ms: i64) -> Vec<(&State, f64, f64)> {
    let mut by_meeting: HashMap<&str, Vec<&State>> = HashMap::new();
    for s in states {
        by_meeting.entry(s.meeting.as_str()).or_default().push(s);
    }
    let mut out = Vec::new();
    for list in by_meeting.values_mut() {
        list.sort_by_key(|s| s.t);
        for (i, s) in list.iter().enumerate() {
            let until = match list.get(i + 1) {
                Some(next) if next.t - s.t <= MAX_GAP_MS => next.t,
                _ => s.t + TAIL_MS,
            };
            let from = ((s.t - start_ms).max(0)) as f64 / 1000.0;
            let to = ((until - start_ms).min(len_ms)) as f64 / 1000.0;
            if to > from {
                out.push((*s, from, to));
            }
        }
    }
    out
}

/// Состояния → отрезки подсветки собеседников в секундах от начала записи.
///
/// Длительность состояний — как в [`timeline`]. Своя плитка пропускается.
/// Соседние отрезки одного имени склеиваются.
pub fn intervals(states: &[State], start_ms: i64, len_ms: i64) -> Vec<Interval> {
    let mut out: Vec<Interval> = Vec::new();
    for (s, from, to) in timeline(states, start_ms, len_ms) {
        for sp in s.speaking.iter().filter(|sp| !sp.is_self) {
            out.push(Interval { name: sp.name.clone(), from, to });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name).then(a.from.total_cmp(&b.from)));
    let mut merged: Vec<Interval> = Vec::new();
    for iv in out {
        match merged.last_mut() {
            Some(last) if last.name == iv.name && iv.from <= last.to + 0.3 => last.to = last.to.max(iv.to),
            _ => merged.push(iv),
        }
    }
    merged
}

/// Подписать реплики дорожки собеседников именами из Meet.
///
/// Если шлюз различил голоса, решение принимается на голос целиком: все
/// реплики `SPEAKER_01` вместе либо получают одно имя, либо остаются
/// безымянными. Так одна неудачная реплика (перебили, подсветка запоздала)
/// не меняет имя посреди разговора. Реплики без голоса (whisper-server не
/// различает говорящих) решаются каждая сама по себе.
///
/// Имя ставится при явном перевесе: подсветка этого человека покрывает не
/// меньше [`MIN_SHARE`] времени голоса и вдвое больше, чем у следующего. Два
/// голоса могут получить одно имя — это один человек, которого шлюз разрезал
/// надвое. Возвращает, сколько реплик подписано.
pub fn assign_names(track: &mut TrackResult, intervals: &[Interval]) -> usize {
    if intervals.is_empty() || track.segments.is_empty() {
        return 0;
    }
    let spans = spans(track);

    let mut clusters: HashMap<String, Vec<usize>> = HashMap::new();
    let mut lone: Vec<usize> = Vec::new();
    for (i, s) in track.segments.iter().enumerate() {
        match &s.speaker {
            Some(sp) => clusters.entry(sp.clone()).or_default().push(i),
            None => lone.push(i),
        }
    }

    let mut names: Vec<Option<String>> = vec![None; track.segments.len()];
    for members in clusters.values() {
        let name = pick(members.iter().map(|&i| spans[i]), intervals);
        for &i in members {
            names[i] = name.clone();
        }
    }
    for i in lone {
        names[i] = pick(std::iter::once(spans[i]), intervals);
    }

    let mut named = 0;
    for (s, name) in track.segments.iter_mut().zip(names) {
        if name.is_some() {
            named += 1;
        }
        s.name = name;
    }
    named
}

/// Начало и конец каждой реплики. Конец — от сервера, а без него — начало
/// следующей реплики дорожки, но не дальше [`MAX_SEGMENT_SEC`].
fn spans(track: &TrackResult) -> Vec<(f64, f64)> {
    let mut starts: Vec<f64> = track.segments.iter().map(|s| s.start).collect();
    starts.sort_by(f64::total_cmp);
    track
        .segments
        .iter()
        .map(|s| {
            let next = starts.iter().copied().find(|&t| t > s.start);
            let end = s
                .end
                .filter(|&e| e > s.start)
                .or(next)
                .unwrap_or(s.start + 1.0)
                .min(s.start + MAX_SEGMENT_SEC);
            (s.start, end)
        })
        .collect()
}

fn pick(spans: impl Iterator<Item = (f64, f64)>, intervals: &[Interval]) -> Option<String> {
    let mut total = 0.0;
    let mut scores: HashMap<&str, f64> = HashMap::new();
    for (from, to) in spans {
        total += to - from;
        for iv in intervals {
            let overlap = (to.min(iv.to + PAD_SEC) - from.max(iv.from - PAD_SEC)).max(0.0);
            if overlap > 0.0 {
                *scores.entry(iv.name.as_str()).or_default() += overlap;
            }
        }
    }
    if total <= 0.0 {
        return None;
    }
    let mut ranked: Vec<(&str, f64)> = scores.into_iter().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    let (best, score) = *ranked.first()?;
    let second = ranked.get(1).map_or(0.0, |r| r.1);
    (score >= MIN_SHARE * total && score >= MARGIN * second).then(|| best.to_string())
}

/// Отрезки записи (секунды от начала), когда свой микрофон в Meet был выключен.
///
/// Длительность состояний — как в [`timeline`]. Выключенным считается только
/// время, про которое расширение прямо сообщило `"off"`: без сведений микрофон
/// мог быть и включён. Если в те же секунды в другой вкладке Meet микрофон был
/// включён, время не выключенное — там человек мог говорить.
pub fn muted_spans(states: &[State], start_ms: i64, len_ms: i64) -> Vec<(f64, f64)> {
    let (mut off, mut on) = (Vec::new(), Vec::new());
    for (s, from, to) in timeline(states, start_ms, len_ms) {
        match s.mic_off() {
            Some(true) => off.push((from, to)),
            Some(false) => on.push((from, to)),
            None => {}
        }
    }
    subtract(join(off), &join(on))
}

/// Отсортировать и склеить касающиеся отрезки.
fn join(mut spans: Vec<(f64, f64)>) -> Vec<(f64, f64)> {
    spans.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut out: Vec<(f64, f64)> = Vec::new();
    for (from, to) in spans {
        match out.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => out.push((from, to)),
        }
    }
    out
}

/// Отрезки `spans` за вычетом `holes` (оба отсортированы и склеены).
fn subtract(spans: Vec<(f64, f64)>, holes: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    for (mut from, to) in spans {
        for &(h_from, h_to) in holes {
            if h_to <= from || h_from >= to {
                continue;
            }
            if h_from > from {
                out.push((from, h_from));
            }
            from = h_to;
            if from >= to {
                break;
            }
        }
        if from < to {
            out.push((from, to));
        }
    }
    out
}

/// Убрать из дорожки микрофона реплики, сказанные при выключенном микрофоне
/// Meet. Возвращает, сколько убрано.
///
/// В звонок они не ушли, а без наушников это чаще всего собеседники из
/// динамиков, расслышанные так криво, что `echo.rs` их не узнаёт: «The Cerrito
/// one…» вместо «The Corrigo one…». Реплика убирается, только если микрофон
/// был выключен всё её время с запасом [`MUTED_GRACE_SEC`] по краям. Звук не
/// трогается: ошибётся расширение — запись расшифровывается заново.
pub fn drop_muted(mic: &mut TrackResult, muted: &[(f64, f64)]) -> usize {
    if muted.is_empty() || mic.segments.is_empty() {
        return 0;
    }
    // Конец — свой от сервера, без ограничения длины: длинная реплика, у
    // которой выключенной была только первая половина, остаётся.
    let ends: Vec<f64> = spans(mic)
        .into_iter()
        .zip(&mic.segments)
        .map(|((_, capped), s)| s.end.filter(|&e| e > s.start).unwrap_or(capped))
        .collect();
    let silenced: Vec<bool> = mic
        .segments
        .iter()
        .zip(ends)
        .map(|(s, end)| {
            muted.iter().any(|&(from, to)| from <= s.start - MUTED_GRACE_SEC && to >= end + MUTED_GRACE_SEC)
        })
        .collect();
    let before = mic.segments.len();
    let mut flags = silenced.into_iter();
    mic.segments.retain(|_| !flags.next().unwrap_or(false));
    let dropped = before - mic.segments.len();
    // Сплошной текст без сегментов `merge_markdown` пишет хвостовым блоком —
    // как и в `echo.rs`, он вернул бы всё убранное.
    if dropped > 0 && mic.segments.is_empty() {
        mic.text.clear();
    }
    dropped
}

/// Когда шла запись: начало и длина в миллисекундах. Конец — `ended_ms` из
/// `.meta.json`, длина — по WAV.
fn recording_window(meta_path: &Path, wav: &Path) -> Option<(i64, i64)> {
    let meta: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(meta_path).ok()?).ok()?;
    let ended_ms = meta.get("ended_ms")?.as_i64()?;
    let bytes = std::fs::metadata(wav).ok()?.len();
    let len_ms = (bytes.saturating_sub(crate::WAV_HEADER_BYTES) / (crate::WAV_BYTES_PER_SEC / 1000)) as i64;
    Some((ended_ms - len_ms, len_ms))
}

/// Всё вместе для одной записи: когда она шла (`ended_ms` из `.meta.json` и
/// длина системной WAV), что показывал Meet в эти секунды, кого как назвать.
/// `None` — сопоставлять не с чем (старая запись без `ended_ms`, расширения
/// нет, Meet в это время не был открыт).
pub fn name_others(meta_path: &Path, system_wav: &Path, track: &mut TrackResult) -> Option<usize> {
    let (start_ms, len_ms) = recording_window(meta_path, system_wav)?;
    let states = load_states(&events_dir()?, start_ms, start_ms + len_ms);
    let found = intervals(&states, start_ms, len_ms);
    if found.is_empty() {
        return None;
    }
    Some(assign_names(track, &found))
}

/// Всё вместе для дорожки микрофона одной записи: убрать сказанное при
/// выключенном микрофоне Meet. `None` — расширение в секунды записи не
/// сообщало, что микрофон выключен.
pub fn drop_muted_speech(meta_path: &Path, mic_wav: &Path, mic: &mut TrackResult) -> Option<usize> {
    let (start_ms, len_ms) = recording_window(meta_path, mic_wav)?;
    let states = load_states(&events_dir()?, start_ms, start_ms + len_ms);
    let muted = muted_spans(&states, start_ms, len_ms);
    if muted.is_empty() {
        return None;
    }
    Some(drop_muted(mic, &muted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcribe::{Label, Segment};

    fn сост(t: i64, говорят: &[&str]) -> State {
        State {
            t,
            meeting: "abc-defg-hij".into(),
            speaking: говорят
                .iter()
                .map(|n| Speaker { pid: format!("id-{n}"), name: n.to_string(), is_self: false })
                .collect(),
            mic: None,
        }
    }

    fn мик(t: i64, состояние: &str) -> State {
        State { mic: Some(состояние.into()), ..сост(t, &[]) }
    }

    fn моя(start: f64, end: f64, text: &str) -> Segment {
        Segment { start, label: Label::Owner, text: text.into(), speaker: None, end: Some(end), name: None }
    }

    fn тексты(t: &TrackResult) -> Vec<&str> {
        t.segments.iter().map(|s| s.text.as_str()).collect()
    }

    fn реплика(start: f64, end: f64, голос: Option<&str>) -> Segment {
        Segment {
            start,
            label: Label::Others,
            text: "…".into(),
            speaker: голос.map(str::to_string),
            end: Some(end),
            name: None,
        }
    }

    fn отрезок(name: &str, from: f64, to: f64) -> Interval {
        Interval { name: name.into(), from, to }
    }

    fn дорожка(реплики: Vec<Segment>) -> TrackResult {
        TrackResult { segments: реплики, text: String::new() }
    }

    fn имена(t: &TrackResult) -> Vec<Option<&str>> {
        t.segments.iter().map(|s| s.name.as_deref()).collect()
    }

    // ---- хост ----

    fn сообщение(json: &str) -> Vec<u8> {
        let mut v = (json.len() as u32).to_ne_bytes().to_vec();
        v.extend_from_slice(json.as_bytes());
        v
    }

    #[test]
    fn хост_узнаётся_по_origin_расширения() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_host_invocation(&args(&["meetrec", "chrome-extension://fbcb/"])));
        assert!(is_host_invocation(&args(&["meetrec", "chrome-extension://fbcb/", "--parent-window=0"])));
        assert!(!is_host_invocation(&args(&["meetrec"])));
        assert!(!is_host_invocation(&args(&["chrome-extension://только-имя-программы"])));
    }

    #[test]
    fn сообщения_читаются_по_длине_и_кончаются_с_каналом() {
        let mut поток = сообщение(r#"{"type":"hello"}"#);
        поток.extend(сообщение(r#"{"a":1}"#));
        let mut r = std::io::Cursor::new(поток);
        assert_eq!(read_message(&mut r).unwrap().unwrap(), br#"{"type":"hello"}"#);
        assert_eq!(read_message(&mut r).unwrap().unwrap(), br#"{"a":1}"#);
        assert_eq!(read_message(&mut r).unwrap(), None, "канал закрыт — конец");
    }

    #[test]
    fn огромное_сообщение_отклоняется() {
        let mut r = std::io::Cursor::new(((MAX_MESSAGE + 1) as u32).to_ne_bytes().to_vec());
        assert!(read_message(&mut r).is_err());
    }

    #[test]
    fn hello_получает_ответ_с_версией() {
        let Handled::Reply(v) = handle(br#"{"type":"hello"}"#, 0) else { panic!("нет ответа") };
        assert_eq!(v["ok"], true);
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
        let mut out = Vec::new();
        write_message(&mut out, &v).unwrap();
        let len = u32::from_ne_bytes(out[..4].try_into().unwrap()) as usize;
        assert_eq!(len, out.len() - 4);
    }

    #[test]
    fn состояние_сохраняется_очищенным() {
        let now = 1_764_000_000_000;
        let msg = format!(
            r#"{{"type":"state","t":{now},"meeting":"abc-defg-hij","speaking":[
                {{"pid":"p1","name":"  Иван\n Петров ","self":false}},
                {{"pid":"p2","name":"   "}},
                {{"pid":"p3","name":"Я","self":true}}]}}"#
        );
        let Handled::Store(s) = handle(msg.as_bytes(), now) else { panic!("не сохранено") };
        assert_eq!(s.speaking.len(), 2, "пустое имя выброшено");
        assert_eq!(s.speaking[0].name, "Иван Петров");
        assert!(s.speaking[1].is_self);
    }

    #[test]
    fn мусор_и_чужое_время_не_сохраняются() {
        let now = 1_764_000_000_000;
        assert_eq!(handle(b"not json", now), Handled::Ignore);
        assert_eq!(handle(br#"{"type":"unknown"}"#, now), Handled::Ignore);
        let далеко = format!(r#"{{"type":"state","t":{},"meeting":"m","speaking":[]}}"#, now - 3_600_000);
        assert_eq!(handle(далеко.as_bytes(), now), Handled::Ignore, "час назад — не живое событие");
    }

    #[test]
    fn манифест_хоста_пускает_только_наше_расширение() {
        let m: serde_json::Value =
            serde_json::from_str(&host_manifest(Path::new("/Applications/MeetRec.app/Contents/MacOS/x"))).unwrap();
        assert_eq!(m["name"], HOST_NAME);
        assert_eq!(m["type"], "stdio");
        assert_eq!(m["path"], "/Applications/MeetRec.app/Contents/MacOS/x");
        assert_eq!(m["allowed_origins"], serde_json::json!([format!("chrome-extension://{EXTENSION_ID}/")]));
    }

    /// `sha2` в зависимостях только на macOS (`Cargo.toml`), отсюда `cfg`.
    #[cfg(target_os = "macos")]
    #[test]
    fn id_расширения_выводится_из_ключа_в_манифесте() {
        use sha2::{Digest, Sha256};
        let manifest: serde_json::Value =
            serde_json::from_str(include_str!("../../extension/meet/manifest.json")).unwrap();
        let der = base64_decode(manifest["key"].as_str().unwrap());
        let hex = format!("{:x}", Sha256::digest(&der));
        let id: String = hex[..32].chars().map(|c| (b'a' + c.to_digit(16).unwrap() as u8) as char).collect();
        assert_eq!(id, EXTENSION_ID);
    }

    /// Ровно для теста выше: тянуть крейт base64 ради одной строки незачем.
    #[cfg(target_os = "macos")]
    fn base64_decode(s: &str) -> Vec<u8> {
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = Vec::new();
        let (mut acc, mut bits) = (0u32, 0);
        for c in s.bytes().filter(|c| *c != b'=') {
            acc = (acc << 6) | alphabet.iter().position(|a| *a == c).unwrap() as u32;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
            }
        }
        out
    }

    #[test]
    fn идентификатор_совпадает_с_tauri_conf() {
        let conf: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        assert_eq!(conf["identifier"], APP_IDENTIFIER);
    }

    #[test]
    fn события_дописываются_и_читаются_за_окно_записи() {
        let dir = std::env::temp_dir().join(format!("mr-meet-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&dir);
        let t0 = Local::now().timestamp_millis();
        append(&dir, &сост(t0 - 60_000, &["Раньше"])).unwrap();
        append(&dir, &сост(t0, &["Иван"])).unwrap();
        append(&dir, &сост(t0 + 2_000, &[])).unwrap();
        std::fs::write(file_for(&dir, t0), {
            let mut s = std::fs::read_to_string(file_for(&dir, t0)).unwrap();
            s.push_str("битая строка\n");
            s
        })
        .unwrap();
        let states = load_states(&dir, t0, t0 + 5_000);
        assert_eq!(states.len(), 2, "минуту назад — до записи; битая строка пропущена");
        assert_eq!(states[0].speaking[0].name, "Иван");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn звонок_идёт_пока_расширение_шлёт_состояния() {
        let dir = std::env::temp_dir().join(format!("mr-meet-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&dir);
        let t0 = Local::now().timestamp_millis();
        assert!(!call_in_progress(&dir, t0), "событий нет — звонка нет");

        append(&dir, &сост(t0 - 60_000, &["Иван"])).unwrap();
        append(&dir, &сост(t0 - 5_000, &[])).unwrap();
        assert!(call_in_progress(&dir, t0), "пульс 5 с назад — звонок идёт, хоть никто и не говорит");
        assert!(call_in_progress(&dir, t0 + 9_000), "один-два потерянных пульса не обрывают звонок");
        assert!(!call_in_progress(&dir, t0 + 11_000), "после выхода расширение молчит — звонок кончился");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn старые_файлы_событий_удаляются() {
        let dir = std::env::temp_dir().join(format!("mr-meet-{}-{}", std::process::id(), line!()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["2026-09-01.jsonl", "2026-11-20.jsonl", "заметка.txt"] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        prune(&dir, chrono::NaiveDate::from_ymd_opt(2026, 11, 25).unwrap());
        assert!(!dir.join("2026-09-01.jsonl").exists());
        assert!(dir.join("2026-11-20.jsonl").exists());
        assert!(dir.join("заметка.txt").exists(), "чужие файлы не трогаем");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- состояния → отрезки ----

    #[test]
    fn состояние_длится_до_следующего() {
        let start = 1_000_000;
        let states = [сост(start + 1_000, &["Иван"]), сост(start + 4_000, &["Мария"]), сост(start + 6_000, &[])];
        assert_eq!(
            intervals(&states, start, 60_000),
            vec![отрезок("Иван", 1.0, 4.0), отрезок("Мария", 4.0, 6.0)]
        );
    }

    #[test]
    fn после_долгой_тишины_расширения_состояние_не_тянется() {
        let start = 0;
        let states = [сост(1_000, &["Иван"]), сост(60_000, &[])];
        assert_eq!(intervals(&states, start, 120_000), vec![отрезок("Иван", 1.0, 2.0)]);
    }

    #[test]
    fn своя_плитка_не_собеседник() {
        let mut s = сост(1_000, &["Иван"]);
        s.speaking.push(Speaker { pid: "me".into(), name: "Николай".into(), is_self: true });
        let found = intervals(&[s, сост(3_000, &[])], 0, 10_000);
        assert_eq!(found, vec![отрезок("Иван", 1.0, 3.0)]);
    }

    #[test]
    fn отрезки_обрезаются_записью_и_склеиваются() {
        // Состояние выставлено за 2 с до начала записи и подтверждено пульсом.
        let start = 10_000;
        let states = [сост(8_000, &["Иван"]), сост(13_000, &["Иван"]), сост(16_000, &[])];
        assert_eq!(intervals(&states, start, 5_000), vec![отрезок("Иван", 0.0, 5.0)]);
    }

    #[test]
    fn две_встречи_не_смешиваются() {
        let mut чужая = сост(2_000, &["Пётр"]);
        чужая.meeting = "xyz-abcd-efg".into();
        let states = [сост(1_000, &["Иван"]), чужая, сост(5_000, &[])];
        let found = intervals(&states, 0, 10_000);
        assert!(found.contains(&отрезок("Иван", 1.0, 5.0)), "{found:?}");
        assert!(found.contains(&отрезок("Пётр", 2.0, 3.0)), "у второй встречи свой ход времени: {found:?}");
    }

    // ---- отрезки → имена ----

    #[test]
    fn голос_получает_имя_того_кого_подсвечивали() {
        let mut t = дорожка(vec![
            реплика(0.0, 4.0, Some("SPEAKER_00")),
            реплика(5.0, 9.0, Some("SPEAKER_01")),
            реплика(10.0, 12.0, Some("SPEAKER_00")),
        ]);
        let iv = [отрезок("Иван", 0.2, 4.1), отрезок("Мария", 5.3, 9.0), отрезок("Иван", 10.0, 11.5)];
        assert_eq!(assign_names(&mut t, &iv), 3);
        assert_eq!(имена(&t), vec![Some("Иван"), Some("Мария"), Some("Иван")]);
    }

    #[test]
    fn решение_на_голос_целиком_а_не_на_реплику() {
        // Во второй реплике Ивана подсветка ушла на Марию (перебила), но
        // голос в целом — Иван, и вторая реплика остаётся его.
        let mut t = дорожка(vec![
            реплика(0.0, 10.0, Some("SPEAKER_00")),
            реплика(20.0, 22.0, Some("SPEAKER_00")),
        ]);
        let iv = [отрезок("Иван", 0.0, 10.0), отрезок("Мария", 20.0, 22.0)];
        assert_eq!(assign_names(&mut t, &iv), 2);
        assert_eq!(имена(&t), vec![Some("Иван"), Some("Иван")]);
    }

    #[test]
    fn без_перевеса_имя_не_ставится() {
        let mut t = дорожка(vec![реплика(0.0, 10.0, Some("SPEAKER_00"))]);
        // Оба подсвечены поровну — это не повод выбрать одного.
        let iv = [отрезок("Иван", 0.0, 5.0), отрезок("Мария", 5.0, 10.0)];
        assert_eq!(assign_names(&mut t, &iv), 0);
        assert_eq!(имена(&t), vec![None]);
    }

    #[test]
    fn мало_подсветки_имя_не_ставится() {
        let mut t = дорожка(vec![реплика(0.0, 10.0, Some("SPEAKER_00"))]);
        let iv = [отрезок("Иван", 0.0, 2.0)];
        assert_eq!(assign_names(&mut t, &iv), 0, "2.5 с из 10 — меньше половины");
    }

    #[test]
    fn без_диаризации_каждая_реплика_сама_по_себе() {
        let mut t = дорожка(vec![реплика(0.0, 3.0, None), реплика(3.0, 6.0, None), реплика(6.0, 9.0, None)]);
        let iv = [отрезок("Иван", 0.0, 3.0), отрезок("Мария", 3.0, 6.0)];
        assign_names(&mut t, &iv);
        assert_eq!(имена(&t), vec![Some("Иван"), Some("Мария"), None]);
    }

    #[test]
    fn два_голоса_одного_человека_получают_одно_имя() {
        let mut t = дорожка(vec![реплика(0.0, 5.0, Some("SPEAKER_00")), реплика(6.0, 9.0, Some("SPEAKER_02"))]);
        let iv = [отрезок("Иван", 0.0, 9.0)];
        assign_names(&mut t, &iv);
        assert_eq!(имена(&t), vec![Some("Иван"), Some("Иван")]);
    }

    #[test]
    fn конец_реплики_без_end_берётся_по_следующей() {
        let mut a = реплика(0.0, 0.0, None);
        a.end = None;
        let mut b = реплика(8.0, 0.0, None);
        b.end = None;
        let t = дорожка(vec![a, b]);
        assert_eq!(spans(&t), vec![(0.0, 8.0), (8.0, 9.0)]);
    }

    #[test]
    fn нет_событий_ничего_не_меняет() {
        let mut t = дорожка(vec![реплика(0.0, 3.0, Some("SPEAKER_00"))]);
        assert_eq!(assign_names(&mut t, &[]), 0);
        assert_eq!(имена(&t), vec![None]);
    }

    // ---- свой микрофон в Meet ----

    #[test]
    fn состояние_микрофона_сохраняется_только_известное() {
        let now = 1_764_000_000_000;
        let сообщение_с = |mic: &str| format!(r#"{{"type":"state","t":{now},"meeting":"m","speaking":[],"mic":{mic}}}"#);
        let Handled::Store(s) = handle(сообщение_с(r#""off""#).as_bytes(), now) else { panic!() };
        assert_eq!(s.mic.as_deref(), Some("off"));
        let Handled::Store(s) = handle(сообщение_с(r#""сломано""#).as_bytes(), now) else { panic!() };
        assert_eq!(s.mic, None, "непонятное значение — ничего не известно");
        let Handled::Store(s) = handle(сообщение_с("null").as_bytes(), now) else { panic!() };
        assert_eq!(s.mic, None, "расширение не нашло кнопку");
    }

    #[test]
    fn строки_старого_расширения_читаются_и_пишутся_как_раньше() {
        let s: State = serde_json::from_str(r#"{"t":1,"meeting":"m","speaking":[]}"#).unwrap();
        assert_eq!(s.mic, None);
        assert!(!serde_json::to_string(&s).unwrap().contains("mic"));
    }

    #[test]
    fn выключенный_микрофон_длится_до_включения() {
        let states = [мик(1_000, "off"), мик(6_000, "off"), мик(9_000, "on"), мик(12_000, "off"), сост(14_000, &[])];
        assert_eq!(muted_spans(&states, 0, 60_000), vec![(1.0, 9.0), (12.0, 14.0)]);
    }

    #[test]
    fn без_сведений_микрофон_не_считается_выключенным() {
        // Старое расширение, затем пропал пульс: выключенным знаем только 1–2 с.
        let states = [сост(0, &[]), мик(1_000, "off"), мик(60_000, "on")];
        assert_eq!(muted_spans(&states, 0, 120_000), vec![(1.0, 2.0)]);
    }

    #[test]
    fn включённый_микрофон_в_другой_вкладке_перевешивает() {
        let mut другая = мик(4_000, "on");
        другая.meeting = "xyz-abcd-efg".into();
        let states = [мик(0, "off"), другая, мик(5_000, "off"), мик(10_000, "on")];
        assert_eq!(muted_spans(&states, 0, 60_000), vec![(0.0, 4.0), (5.0, 10.0)]);
    }

    #[test]
    fn сказанное_при_выключенном_микрофоне_убирается() {
        let mut t = дорожка(vec![
            моя(10.0, 14.0, "The Cerrito one is with how people grew up"),
            моя(31.0, 32.0, "Yep, I can take it."),
            моя(40.0, 45.0, "our time zone here"),
        ]);
        t.text = "весь текст".into();
        // Выключен 0–30.5 и 35–60: «Yep» сказано через полсекунды после включения.
        assert_eq!(drop_muted(&mut t, &[(0.0, 30.5), (35.0, 60.0)]), 2);
        assert_eq!(тексты(&t), ["Yep, I can take it."]);
        assert!(!t.text.is_empty());
    }

    #[test]
    fn реплика_у_края_выключенного_микрофона_остаётся() {
        let mut t = дорожка(vec![моя(0.5, 3.0, "сказал и выключил"), моя(20.0, 29.0, "включил и сказал")]);
        assert_eq!(drop_muted(&mut t, &[(3.5, 28.0)]), 0);
    }

    #[test]
    fn длинная_реплика_с_включённым_концом_остаётся() {
        let mut t = дорожка(vec![моя(5.0, 50.0, "долго")]);
        assert_eq!(drop_muted(&mut t, &[(0.0, 40.0)]), 0, "конец реплики — при включённом микрофоне");
    }

    #[test]
    fn убрано_всё_и_хвостовой_текст_не_возвращается() {
        let mut t = дорожка(vec![моя(10.0, 12.0, "чужое")]);
        t.text = "чужое".into();
        assert_eq!(drop_muted(&mut t, &[(0.0, 60.0)]), 1);
        assert!(t.text.is_empty());
    }
}
