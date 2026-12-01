// В релизе консольного окна за GUI быть не должно. Раньше это означало, что
// eprintln! из аудио-потока в релизе улетал в никуда — единственным способом
// увидеть, что происходит, была отладочная сборка с консолью. С
// tauri-plugin-log (см. main()) лог теперь пишется в файл в любой сборке;
// консоль в отладке остаётся удобством, а не единственным источником истины.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod calendar;
mod config;
mod delete;
mod echo;
mod i18n;
mod imbalance;
mod live;
mod local;
mod meet_names;
mod rename;
mod retention;
mod screen;
mod status;
mod transcribe;
mod whisper_cpp;
mod tray;
mod update;

use audio::Ctl;
use config::Config;
use imbalance::Cache;
use meeting_recorder::session::Event;
use serde::{Deserialize, Serialize};
use status::{Snapshot, Status};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{channel, Sender};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, WindowEvent};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};
use tauri_plugin_log::{Target, TargetKind};

/// Корень записей. Тот же, что у консольного бинаря (`src/main.rs`): разъедься
/// эти два пути, GUI перестал бы показывать записи, сделанные консолью, — а
/// консоль остаётся инструментом отладки того же ядра.
///
/// Конкретная запись ложится в месячную подпапку, см. `storage::month_dir`.
#[cfg(target_os = "windows")]
fn recordings_root() -> PathBuf {
    let home = std::env::var("USERPROFILE").expect("%USERPROFILE% обязан быть установлен");
    PathBuf::from(home).join("Recordings")
}

#[cfg(target_os = "macos")]
fn recordings_root() -> PathBuf {
    let home = std::env::var("HOME").expect("$HOME обязан быть установлен");
    PathBuf::from(home).join("Recordings")
}

/// Канал в аудио-поток. `Mutex` — потому что `tauri::State` шарится между
/// потоками, а `Sender` не `Sync`.
struct Cmd(Mutex<Sender<Ctl>>);

impl Cmd {
    fn send(&self, c: Ctl) -> Result<(), String> {
        self.0
            .lock()
            .map_err(|e| e.to_string())?
            .send(c)
            .map_err(|_| "аудио-поток не отвечает".to_string())
    }
}

/// Managed-обёртка над `audio::MonitorEpoch`: тот же счётчик, что видит
/// аудио-поток (см. его докблок), нужен и здесь — `set_monitor` обязан
/// ответить окну номером эпохи ДО того, как аудио-поток обработает команду
/// (это и есть сама причина гонки, которую эпоха лечит), поэтому команда не
/// ждёт ответа с провода, а читает общий счётчик напрямую.
struct MonitorEpochState(audio::MonitorEpoch);

/// Одна ждущая или обрабатываемая транскрипция.
#[derive(Clone, PartialEq, Debug)]
struct QueueItem {
    folder: Option<String>,
    base: String,
}

/// Что стало с записью, которую попросили отменить.
///
/// Три исхода, а не «получилось / не получилось», потому что снаружи они
/// требуют разного: снятую из хвоста очереди никто больше не тронет, и сказать
/// об этом обязана сама команда; прерванную на ходу объявляет воркер, когда
/// расшифровка действительно остановится; а неизвестную объявлять некому и
/// нечего.
#[derive(PartialEq, Debug)]
enum Cancelled {
    /// Записи нет ни в очереди, ни в работе — отменять нечего. Не ошибка:
    /// расшифровка могла закончиться ровно между показом меню и нажатием.
    Unknown,
    /// Стояла в очереди и снята, не начавшись. Внутри — кому и какую позицию
    /// сообщить заново; идущая запись сюда НЕ попадает (см. `cancel`).
    Dropped(Vec<(usize, QueueItem)>),
    /// Обрабатывалась прямо сейчас: воркеру послан сигнал остановиться.
    /// Внутри — id задач шлюза, накопленных для неё (см. поле `jobs`),
    /// заодно отобранные из-под того же лока, что принял решение
    /// «идущая, гасим». Отдельный вызов за теми же id уже ПОСЛЕ этого не
    /// годится: между возвратом `cancel()` и следующим захватом лока воркер,
    /// разбуженный нашим же `oneshot`, успевает дойти до `finish_front()` и
    /// опустошить `jobs` первым — и тогда `DELETE` на шлюз просто не улетает.
    Stopped(Vec<String>),
}

/// Изменяемая часть очереди — под одним локом целиком.
///
/// Разложить эти три поля по трём мьютексам значило бы завести гонку на ровном
/// месте: отмена решает, снимать запись из списка или прерывать её на ходу,
/// ровно по тому, начал ли воркер `items[0]`. Читайся `items` и `running`
/// порознь, отмена успела бы застать «ещё не начал» между `recv` воркера и
/// подъёмом флага — и вычеркнула бы из списка запись, которая уже пошла в
/// работу и всё равно дошла бы до конца.
#[derive(Default)]
struct Pending {
    items: VecDeque<QueueItem>,
    /// Поднят на всё время обработки `items[0]`, отдельно от `cancel`: послать
    /// в `oneshot` можно ровно один раз, поэтому после первой отмены `cancel`
    /// пуст — и без этого флага повторное нажатие приняло бы идущую запись за
    /// ещё не начатую и вычеркнуло бы её из `items`, а воркер потом снял бы с
    /// фронта уже чужую.
    running: bool,
    /// Куда сказать идущей расшифровке «хватит». `Some` ровно тогда, когда
    /// `running` поднят и отмены ещё не было.
    cancel: Option<tokio::sync::oneshot::Sender<()>>,
    /// Идентификаторы задач шлюза, уже отправленных для `items[0]`.
    ///
    /// Живут под тем же локом, что `running` и `cancel`, по той же причине:
    /// отмена решает «снять из очереди или прервать на ходу» и «что гасить на
    /// шлюзе» одним снимком. Читайся они порознь, отмена успела бы взять id
    /// уже следующей записи.
    jobs: Vec<String>,
}

/// Очередь транскрипций на всё приложение: `items[0]` обрабатывается прямо
/// сейчас (или вот-вот начнёт), `items[1..]` ждут своей очереди в порядке
/// постановки.
///
/// Один воркер (см. `spawn_transcribe_worker`) читает `rx` строго
/// последовательно — это и есть очередь, а не просто «не начинать вторую,
/// пока не кончится первая», как было раньше: там второй клик отвечал
/// ошибкой и требовал повторного клика вручную после первой.
///
/// `items` и канал меняются под одним и тем же локом (`enqueue`), поэтому
/// порядок в `items` всегда совпадает с порядком, в котором воркер реально
/// получит записи — иначе позиции, которые видит UI, могли бы разойтись с
/// тем, что происходит на самом деле.
///
/// **Отмена ломает равенство «канал = очередь», но не порядок.** Забрать
/// запись из середины `tokio::mpsc` нельзя, поэтому `cancel` вычёркивает её
/// только из `items` — в канале остаётся мёртвая запись. Уцелевшее свойство:
/// `items` всегда ПОДПОСЛЕДОВАТЕЛЬНОСТЬ того, что ещё лежит в канале. Значит,
/// пришедшая воркеру запись, не совпавшая с текущим фронтом, — это в точности
/// отменённая, и её надо пропустить; проверку делает `start_front`.
struct TranscribeQueue {
    pending: Mutex<Pending>,
    tx: tokio::sync::mpsc::UnboundedSender<QueueItem>,
}

impl TranscribeQueue {
    fn new() -> (Self, tokio::sync::mpsc::UnboundedReceiver<QueueItem>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (Self { pending: Mutex::new(Pending::default()), tx }, rx)
    }

    /// Ставит запись в очередь, если её там ещё нет — двойной клик по кнопке
    /// не создаёт вторую копию, а просто отдаёт ту же позицию, что и первый.
    /// Позиция 1-индексирована: 1 — обрабатывается прямо сейчас, 2 —
    /// следующая, и так далее.
    fn enqueue(&self, item: QueueItem) -> Result<usize, String> {
        let mut pending = self.pending.lock().map_err(|e| e.to_string())?;
        if let Some(pos) = pending.items.iter().position(|i| *i == item) {
            return Ok(pos + 1);
        }
        pending.items.push_back(item.clone());
        let position = pending.items.len();
        self.tx.send(item).map_err(|_| "воркер транскрипции недоступен".to_string())?;
        Ok(position)
    }

    /// Воркер получил запись из канала и спрашивает разрешения начать.
    ///
    /// `None` — запись отменили, пока она ждала: в `items` её больше нет, а в
    /// канале осталась мёртвая копия (см. докблок типа). Пропустить её здесь
    /// обязательно: иначе расшифровка пошла бы после отмены, а `finish_front`
    /// снял бы с фронта чужую запись.
    ///
    /// `Some(rx)` — можно работать, а по этому каналу придёт отмена.
    fn start_front(&self, item: &QueueItem) -> Option<tokio::sync::oneshot::Receiver<()>> {
        let mut pending = self.pending.lock().expect("лок очереди транскрипции");
        if pending.items.front() != Some(item) {
            return None;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        pending.running = true;
        pending.cancel = Some(tx);
        Some(rx)
    }

    /// Запомнить отправленную задачу шлюза. Зовётся из `run_transcription`
    /// сразу после `submit`, до того как начнётся ожидание.
    fn note_job(&self, job_id: String) {
        let mut pending = self.pending.lock().expect("лок очереди транскрипции");
        pending.jobs.push(job_id);
    }

    /// Убирает обработанную запись с фронта и отдаёт тех, кто остался — под
    /// тем же локом, что и `enqueue`, чтобы снимок для пересчёта позиций не
    /// мог оказаться устаревшим уже в момент чтения.
    fn finish_front(&self) -> Vec<QueueItem> {
        let mut pending = self.pending.lock().expect("лок очереди транскрипции");
        pending.running = false;
        pending.cancel = None;
        pending.jobs.clear();
        pending.items.pop_front();
        pending.items.iter().cloned().collect()
    }

    /// Снимает запись с очереди или останавливает её на ходу.
    ///
    /// Идущая запись из `items` НЕ вычёркивается: её снимет с фронта
    /// `finish_front`, когда воркер действительно остановится. Вычеркнуть её
    /// здесь значило бы сдвинуть фронт под работающим воркером, и тот снял бы
    /// потом следующую, ни разу не начатую.
    ///
    /// В `Dropped` едут только ждущие и только с новыми позициями: идущей
    /// записи `queued:1` слать нельзя — на экране у неё стадия («отправка»,
    /// «расшифровка»), и позиция поверх стадии выглядела бы откатом назад.
    fn cancel(&self, item: &QueueItem) -> Result<Cancelled, String> {
        let mut pending = self.pending.lock().map_err(|e| e.to_string())?;
        let Some(pos) = pending.items.iter().position(|i| i == item) else {
            return Ok(Cancelled::Unknown);
        };
        if pos == 0 && pending.running {
            // `take` — потому что послать в oneshot можно единожды; повторное
            // нажатие попадёт сюда же по флагу `running` и просто ничего не
            // сделает.
            if let Some(tx) = pending.cancel.take() {
                let _ = tx.send(());
            }
            // Забираем id ИЗ ТОГО ЖЕ лока, а не отдельным вызовом снаружи:
            // `tx.send(())` выше будит воркер немедленно, и он может успеть
            // дойти до `finish_front()` (который чистит `jobs`) раньше, чем
            // вызывающий код возьмёт лок ещё раз. Отдельный метод, забирающий
            // `jobs` вторым вызовом уже после `cancel()`, — гонка, которая
            // молча теряет id и оставляет задачу висеть на шлюзе.
            let jobs = std::mem::take(&mut pending.jobs);
            return Ok(Cancelled::Stopped(jobs));
        }
        pending.items.remove(pos);
        let skip = usize::from(pending.running);
        let moved = pending
            .items
            .iter()
            .enumerate()
            .skip(skip)
            .map(|(i, q)| (i + 1, q.clone()))
            .collect();
        Ok(Cancelled::Dropped(moved))
    }

    /// Есть ли запись в очереди — ждёт своей позиции или обрабатывается прямо
    /// сейчас. Не различает эти два случая: обеим нельзя мешать одинаково —
    /// трогать файлы под расшифровкой, которая вот-вот начнётся, так же
    /// плохо, как под той, что уже идёт (см. `recording_busy`).
    fn contains(&self, item: &QueueItem) -> bool {
        self.pending
            .lock()
            .expect("лок очереди транскрипции")
            .items
            .contains(item)
    }
}

/// Занята ли запись прямо сейчас — идёт запись или расшифровка (в очереди или
/// уже в работе). Общая для `delete_recording` и автоочистки: у обеих один и
/// тот же список исключений, и разъехаться этому списку в двух местах нельзя.
fn recording_busy(status: &Status, queue: &TranscribeQueue, folder: Option<&str>, base: &str) -> bool {
    let recording = status
        .snapshot()
        .current_recording
        .is_some_and(|c| Some(c.folder.as_str()) == folder && c.base == base);
    let transcribing = queue.contains(&QueueItem { folder: folder.map(str::to_string), base: base.to_string() });
    recording || transcribing
}

/// Воркер очереди: читает канал строго по одной записи за раз, поэтому
/// параллельных транскрипций не бывает в принципе — не только по логике
/// `enqueue`, но и потому, что второй `.recv()` физически не начнётся, пока
/// первый `await` внутри цикла не вернётся.
///
/// Ошибку `run_transcription` не пробрасывает и не логирует отдельно: она уже
/// ушла тому, кто умеет её показать, через `emit_transcribe_error` внутри
/// самой функции — здесь важно только то, что очередь обязана двигаться
/// дальше независимо от того, чем кончилась предыдущая запись.
///
/// Отмена идущей записи — это `select!`, который бросает саму расшифровку
/// недоделанной. Бросить её безопасно ровно потому, что все точки ожидания у
/// неё сетевые: файлы пишутся сплошным куском в самом конце, между ними нет ни
/// одного `await`, и оборваться посередине набора `.md`/`.txt` расшифровка не
/// может.
///
/// Задание на стороне шлюза при этом НЕ остаётся просто висеть — но гасится
/// не отсюда. `cancel_transcription` (см. её докблок) шлёт `DELETE` по id,
/// отобранным из `Pending::jobs` тем же локом, что разбудил этот `select!`; а
/// если до отмены не дошло, но связь со шлюзом пропала совсем — ту же задачу
/// гасит сам `transcribe::poll_until_done`, вернув `PollLost`. Незагашенными
/// остаются только два случая, и оба осознанно вне объёма: выход из
/// приложения посреди расшифровки (это ближе к персистентной очереди) и
/// отмена во время ещё не завершённого `submit` — id тогда ещё не существует,
/// гасить нечего.
fn spawn_transcribe_worker(
    app: AppHandle,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<QueueItem>,
) {
    tauri::async_runtime::spawn(async move {
        while let Some(item) = rx.recv().await {
            let Some(cancel) = app.state::<TranscribeQueue>().start_front(&item) else {
                // Отменена, пока ждала: об этом уже сказала сама команда.
                continue;
            };
            let stopped = tokio::select! {
                // `biased` — чтобы уже дошедшая до конца расшифровка считалась
                // завершённой, а не отменённой: нажатие, опоздавшее на доли
                // секунды, не должно превращать готовую расшифровку в
                // «отменено» при том, что файлы на диске уже лежат.
                biased;
                _ = run_transcription(item.folder.clone(), item.base.clone(), app.clone()) => false,
                _ = cancel => true,
            };
            if stopped {
                emit_transcribe_cancelled(&app, &item.folder, &item.base);
            }
            let remaining = app.state::<TranscribeQueue>().finish_front();
            for (i, next) in remaining.iter().enumerate() {
                emit_transcribe_progress(&app, &next.folder, &next.base, &format!("queued:{}", i + 1));
            }
        }
    });
}

/// Через сколько чистка старого аудио повторяет обход каталога. Раз в сутки,
/// а не чаще: чистка ходит по файловой системе, и гонять её каждую минуту —
/// работа без пользы. Смену конфига между тиками эта задача не пропускает: у
/// неё нет своего кеша срока, `run_retention_cleanup` читает `Config::load`
/// заново на каждом проходе.
const RETENTION_INTERVAL: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Завести фоновую чистку: один проход сразу после старта и затем по одному
/// на каждые сутки, пока приложение работает.
///
/// `spawn_blocking` вокруг тела, а не голый цикл на async-задаче: в отличие
/// от команд `invoke_handler`, которые Tauri сам разгружает на пул потоков,
/// задача, поднятая напрямую через `async_runtime::spawn`, крутится на общем
/// рантайме — синхронный обход каталога внутри неё держал бы этот рантайм
/// занятым, пока не дочитает диск.
fn spawn_retention_worker(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            let handle = app.clone();
            let _ = tauri::async_runtime::spawn_blocking(move || run_retention_cleanup(&handle)).await;
            tokio::time::sleep(RETENTION_INTERVAL).await;
        }
    });
}

/// Проверка обновлений: сразу после старта и дальше раз в сутки, пока
/// приложение живёт в трее. Результат кладётся в `UpdateState` — для окна,
/// которое поднимется позже, — и уходит событием `update-available` — для
/// окна, которое уже открыто. Любой отказ — в лог и молчание, см. докблок
/// `update.rs`: обновление не повод мешать записывать встречу.
fn spawn_update_worker(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let client = match update::client() {
            Ok(c) => c,
            Err(e) => {
                log::warn!("проверка обновлений: {e}");
                return;
            }
        };
        let current = app.package_info().version.to_string();
        loop {
            match update::fetch_latest(&client).await {
                Ok(latest) => {
                    let skipped = Config::load(&app).update_skipped_version;
                    let found = update::decide(&current, latest, skipped.as_deref());
                    app.state::<update::UpdateState>().set(found.clone());
                    if let Some(r) = found {
                        let _ = app.emit("update-available", &r);
                    }
                }
                Err(e) => log::warn!("проверка обновлений не удалась: {e}"),
            }
            tokio::time::sleep(update::CHECK_INTERVAL).await;
        }
    });
}

/// Что нашла последняя проверка — читается окном при загрузке, тем же
/// приёмом, что `get_state`: событие могло уйти до того, как webview поднялся.
#[tauri::command]
fn update_status(state: tauri::State<update::UpdateState>) -> Option<update::Release> {
    state.get()
}

/// «Позже»: запомнить пропущенную версию и погасить баннер. Гасится ровно
/// эта версия — следующий релиз баннер покажет снова (`update::decide`).
#[tauri::command]
fn update_skip(
    version: String,
    app: AppHandle,
    state: tauri::State<update::UpdateState>,
) -> Result<(), String> {
    let mut cfg = Config::load(&app);
    cfg.update_skipped_version = Some(version);
    cfg.save(&app)?;
    state.set(None);
    Ok(())
}

/// «Проверить обновления» в настройках. В отличие от фоновой проверки, на
/// «Позже» не смотрит и об отказе говорит (`update::check_manually`).
#[tauri::command]
async fn update_check(app: AppHandle) -> Result<update::ManualCheck, update::UpdateError> {
    use update::{err, UpdateError};
    let client = update::client().map_err(|e| UpdateError::with(err::CHECK, e))?;
    let latest = update::fetch_latest(&client)
        .await
        .map_err(|e| UpdateError::with(err::CHECK, e))?
        .ok_or_else(|| UpdateError::with(err::CHECK, "ответ GitHub не разобран"))?;
    Ok(update::check_manually(&app.package_info().version.to_string(), latest))
}

/// Умеет ли приложение поставить обновление само. Окну это нужно заранее —
/// подписать кнопку: «Обновить» на macOS, «Скачать» (страница релиза) на
/// Windows.
#[tauri::command]
fn update_in_app() -> bool {
    cfg!(target_os = "macos")
}

/// «Обновить»: скачать, проверить и поставить новую версию, затем
/// перезапуститься. Удача не возвращается в окно — процесс уходит на
/// перезапуск; ход дела окно видит событиями `update-progress`.
#[tauri::command]
async fn update_install(app: AppHandle) -> Result<(), update::UpdateError> {
    #[cfg(target_os = "macos")]
    {
        let state = app.state::<update::UpdateState>();
        if !state.begin_install() {
            return Err(update::UpdateError::new(update::err::BUSY));
        }
        let result = install_update(&app).await;
        if let Err(e) = &result {
            log::warn!("обновление не установлено: {e}");
            state.end_install();
        }
        result
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        Err(update::UpdateError::with(update::err::INSTALL, "встроенная установка есть только на macOS"))
    }
}

/// Стадия установки для окна: `downloading` (с процентом), `installing`,
/// `restarting`.
#[cfg(target_os = "macos")]
#[derive(Serialize, Clone)]
struct UpdateProgress {
    stage: &'static str,
    percent: Option<u64>,
}

#[cfg(target_os = "macos")]
fn emit_update_progress(app: &AppHandle, stage: &'static str, percent: Option<u64>) {
    let _ = app.emit("update-progress", UpdateProgress { stage, percent });
}

/// Перезапуск оборвал бы запись на полуслове, а во взводе — встречу, о
/// которой приложение как раз спрашивает. Окно гасит кнопку само, но запись
/// могла начаться и после нажатия (хоткей, звонок), поэтому решает снимок.
#[cfg(target_os = "macos")]
fn ensure_idle(app: &AppHandle) -> Result<(), update::UpdateError> {
    match app.state::<Status>().snapshot().state {
        audio::UiState::Idle => Ok(()),
        _ => Err(update::UpdateError::new(update::err::RECORDING)),
    }
}

/// Весь путь установки, кроме флага «уже идёт» (см. `update_install`).
#[cfg(target_os = "macos")]
async fn install_update(app: &AppHandle) -> Result<(), update::UpdateError> {
    use update::{err, install, UpdateError};
    ensure_idle(app)?;
    // `canonicalize` — к настоящему бандлу, если до него дошли по симлинку:
    // подменять и запускать нужно его, а не ссылку.
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map_err(|e| UpdateError::with(err::DEV_BUILD, e))?;
    let bundle = install::bundle_from_exe(&exe).ok_or_else(|| UpdateError::with(err::DEV_BUILD, exe.display()))?;
    let staging = install::Staging::create(&bundle)?;

    let client = update::client().map_err(|e| UpdateError::with(err::DOWNLOAD, e))?;
    let json = update::fetch_latest_json(&client).await.map_err(|e| UpdateError::with(err::CHECK, e))?;
    let current = app.package_info().version.to_string();
    let pkg = install::package_for(&json, &current, std::env::consts::ARCH)?;
    log::info!("обновление: {current} → {}, {}", pkg.version, pkg.url);

    // Событие на каждый процент, а не на каждый кусок сети: кусков у 5 МБ
    // сотни, окну хватит сотни перерисовок.
    let mut shown = None;
    let archive = install::download(&client, &pkg, |done, total| {
        let percent = (done * 100).checked_div(total).unwrap_or(0);
        if shown != Some(percent) {
            shown = Some(percent);
            emit_update_progress(app, "downloading", Some(percent));
        }
    })
    .await?;

    emit_update_progress(app, "installing", None);
    let identifier = app.config().identifier.clone();
    let handle = app.clone();
    let target = bundle.clone();
    // Запись архива, tar, codesign и rename — синхронный ввод-вывод на доли
    // секунды; на общем async-рантайме он держал бы его поток (см.
    // `spawn_retention_worker`).
    tauri::async_runtime::spawn_blocking(move || {
        let new_app = install::unpack(&staging, &archive, &identifier, &pkg.version)?;
        // Ещё раз: пока качали, мог начаться звонок.
        ensure_idle(&handle)?;
        install::replace(&target, &new_app)
    })
    .await
    .map_err(|e| UpdateError::with(err::INSTALL, e))??;

    log::info!("обновление: новый бандл на месте, перезапуск");
    emit_update_progress(app, "restarting", None);
    // Выход тем же путём, что «Выход» из трея: через аудио-поток, который
    // отпускает микрофон и закрывает файлы. Новую версию запустит
    // `RunEvent::Exit` (см. `update::relaunch`).
    app.state::<update::UpdateState>().request_relaunch(bundle);
    match app.state::<Cmd>().0.lock() {
        Ok(tx) => tray::request_quit(app, &tx),
        // Новый бандл уже на месте, отказом это не сделать. Запись не идёт
        // (`ensure_idle`), финализировать нечего — выходим сами.
        Err(_) => app.exit(0),
    }
    Ok(())
}

/// Один проход чистки: какие записи набежали за срок — у тех звук уезжает в
/// корзину. Расшифровка не трогается никогда (см. `retention::delete_audio`).
///
/// Отказ на конфиге (нет срока — то есть «никогда», см. докблок поля в
/// `config.rs`) и отказ на чтении каталога останавливают весь проход — без
/// каталога нечего перебирать. Отказ же на отдельной записи (файл занят,
/// нет прав) — нет: он идёт в лог и не мешает остальным записям этого же
/// прохода.
fn run_retention_cleanup(app: &AppHandle) {
    let Some(days) = Config::load(app).audio_retention_days else {
        return;
    };
    let root = recordings_root();
    let found = match collect_files(&root) {
        Ok(f) => f,
        Err(e) => {
            log::warn!("автоочистка звука: не удалось прочитать {}: {e}", root.display());
            return;
        }
    };
    let list = group_recordings(found.files, &found.transcripts, &found.durations);
    let status = app.state::<Status>();
    let queue = app.state::<TranscribeQueue>();
    let candidates: Vec<retention::Candidate> = list
        .iter()
        .map(|r| retention::Candidate {
            folder: r.folder.clone(),
            base: r.name.clone(),
            has_wav: r.mic || r.system,
            has_transcript: r.transcript,
            busy: recording_busy(&status, &queue, r.folder.as_deref(), &r.name),
        })
        .collect();
    let now = chrono::Local::now();
    for (folder, base) in retention::due_for_cleanup(&candidates, days, now) {
        let dir = match &folder {
            Some(f) => root.join(f),
            None => root.clone(),
        };
        if let Err(e) = retention::delete_audio(&dir, &base) {
            log::warn!("автоочистка звука «{base}»: {e}");
        }
    }
}

/// Одна запись: пара дорожек под общим именем.
///
/// `Eq` из производных убран: появилось поле `f32`, на котором он не выводится.
/// `assert_eq!` в тестах работает и на одном `PartialEq`.
#[derive(Serialize, PartialEq, Debug)]
struct Recording {
    /// `2026-07-17_14-30_zoom` — общая основа обеих дорожек.
    name: String,
    /// Месячная папка или `None` для корня (записи до перехода на папки).
    folder: Option<String>,
    mic: bool,
    system: bool,
    /// Суммарный размер дорожек в байтах.
    size: u64,
    /// Рядом с дорожками лежит папка `<name>.transcript` с готовой расшифровкой.
    ///
    /// Только «да/нет»: разбирать содержимое папки незачем — окну нужно лишь
    /// решить, предлагать ли «Открыть расшифровку» вместо «Расшифровать».
    transcript: bool,
    /// `true` — расшифровка есть, но одна из дорожек не транскрибировалась
    /// (см. `run_transcription`: при частичном отказе он дописывает в начало
    /// `.md` строку `_Дорожка ... не транскрибирована: {e}_`). Заполняется в
    /// `list_recordings` после группировки — та же причина, что у
    /// `quiet_mic`: чтение файла здесь чужое для чистой функции.
    /// `false` и для полной расшифровки, и когда файл не прочитать —
    /// нечитаемый файл не повод предлагать «Расшифровать заново».
    transcript_partial: bool,
    /// Длительность записи в секундах — по более полной из двух дорожек.
    ///
    /// Не по `size`: там сумма обеих дорожек, и оборвавшаяся дорожка сделала бы
    /// из 25 минут «40». См. `duration_sec`.
    duration_sec: u32,
    /// `true` — голос владельца почти не записался: на микрофоне меньше 30 с
    /// речи за всю запись или в расшифровке у владельца почти нет слов (см.
    /// `imbalance::quiet_mic`). Заполняется в `list_recordings` после
    /// группировки — считать это здесь значило бы тащить в чистую функцию
    /// чтение файлов.
    quiet_mic: bool,
    /// `true` — на эту запись прямо сейчас пишутся дорожки. Заполняется в
    /// `list_recordings` после группировки, сверкой со `Status::current_recording`
    /// — та же причина, что у `quiet_mic`: группировка чистая и файлов не
    /// читает, а это сверка не с диском, а с состоянием аудио-потока.
    recording_now: bool,
    /// Во время записи человек выключал микрофон — тишина в его дорожке
    /// намеренная. Окно пишет об этом в строке записи. Заполняется в
    /// `list_recordings` из файла-спутника.
    mic_muted: bool,
}

#[tauri::command]
fn send_event(name: &str, state: tauri::State<Cmd>, app: AppHandle) -> Result<(), String> {
    let ctl = match name {
        "confirm" => Ctl::Event(Event::UserConfirmed),
        "decline" => Ctl::Event(Event::UserDeclined),
        "start" => Ctl::Event(Event::ManualStart),
        "stop" => Ctl::Event(Event::ManualStop),
        // Toggle — не событие ядра: что делать, знает только машина (см. Ctl).
        "toggle" => Ctl::Toggle,
        other => return Err(format!("неизвестное событие: {other}")),
    };
    // Ошибку увидит и нажавший (она вернётся в webview), но одного этого мало:
    // кнопка в окне — не единственный вход, а причина у всех входов общая.
    // Поэтому провал send здесь — такой же фатальный случай, как в трее и на
    // хоткее, и объявляется он одинаково.
    state
        .send(ctl)
        .inspect_err(|_| status::fatal(&app, status::DEAD.to_string()))
}

/// Текущее состояние целиком — для тех, кто опоздал на события.
///
/// Без этой команды webview узнаёт состояние только из `emit`, а `emit` уходит
/// лишь на изменении и только уже подписанным. Значит, страница, загрузившаяся
/// после старта аудио-потока (то есть всегда) или перезагруженная посреди
/// записи, осталась бы с захардкоженным «Ожидание встречи» из `index.html` —
/// вплоть до следующей смены состояния. См. `status` целиком.
#[tauri::command]
fn get_state(status: tauri::State<Status>) -> Snapshot {
    status.snapshot()
}

/// Сколько байт занимает секунда записи.
///
/// Формат дорожки задан в одном месте — `storage::WavSink::create`: моно,
/// `SAMPLE_RATE`, 16 бит на отсчёт. Считаем отсюда, а не константой 32000,
/// чтобы смена частоты дискретизации в ядре не оставила здесь молча врущую
/// арифметику.
const WAV_BYTES_PER_SEC: u64 = meeting_recorder::storage::SAMPLE_RATE as u64 * 2;

/// Длина заголовка WAV, который пишет `hound` для моно 16 бит.
///
/// `hound` выбирает `PCMWAVEFORMAT` для всего, что не больше двух каналов и не
/// глубже 16 бит (`WavWriter::new_with_spec_ex`), а у него заголовок ровно 44
/// байта: RIFF (12) + `fmt ` (24) + шапка `data` (8). Величина мелкая — 44
/// байта это 1,4 мс, — но вычитается честно, чтобы недописанный файл из одного
/// заголовка давал ноль, а не единицу.
const WAV_HEADER_BYTES: u64 = 44;

/// Длительность дорожки в секундах по её размеру на диске.
///
/// Читать заголовок каждого файла было бы точнее лишь на бумаге: длину данных
/// `hound` пишет туда же, откуда мы её и берём, — из размера файла, — а обход
/// каталога и так знает размер из `metadata()`, без единого открытия файла.
///
/// Обрезка вниз намеренная: «40 мин» у записи 40:59 честнее, чем «41».
/// `saturating_sub` закрывает недописанный или чужой файл короче заголовка.
fn duration_sec(track_bytes: u64) -> u32 {
    (track_bytes.saturating_sub(WAV_HEADER_BYTES) / WAV_BYTES_PER_SEC) as u32
}

/// Файл-спутник `<основа>.meta.json`, который пишет `close_sinks` в ядре
/// (`src/app.rs::SinkFactory::write_meta`) в момент финализации дорожек.
///
/// Только `duration_sec` разбирается — `v` в поле не заведён специально:
/// формат сегодня один-единственный, и место под будущую несовместимую
/// правку не то же самое, что код, который её уже умеет читать. Незнакомые
/// поля `serde` тихо игнорирует сам по себе.
#[derive(Deserialize)]
struct RecordingMeta {
    #[serde(default)]
    duration_sec: u32,
    /// Сколько секунд человек держал микрофон выключенным; у записей до этой
    /// правки и у записей без выключения поля нет — это ноль.
    #[serde(default)]
    mic_muted_sec: u32,
}

/// Файл-спутник целиком, если он лежит рядом и читается.
///
/// `None` — файла нет, он не открылся или его содержимое не разбирается как
/// JSON нужной формы: во всех трёх случаях вызывающий обязан молча откатиться
/// на расчёт по размеру `.wav` (`duration_sec` выше), а не уронить список
/// записей. Битый файл-спутник — это файл, у которого повезло меньше, чем
/// дорожкам, а не повод перестать показывать запись целиком.
fn read_meta(path: &Path) -> Option<RecordingMeta> {
    let content = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<RecordingMeta>(&content).ok()
}

/// Склеить дорожки в записи по основе имени И папке.
///
/// Имя дорожки — `{основа}.{mic|system}.wav`, где основа это
/// `YYYY-MM-DD_HH-MM_источник` с необязательным `_N` у повторов в ту же минуту
/// (см. `app::free_name_pair`). Группируем срезанием суффикса дорожки: пара
/// склеивается обратно ровно тем же правилом, которым её разложили.
///
/// **Ключ — пара `(base, folder)`, а не одна `base`.** Прежняя версия считала
/// «дата в основе однозначно задаёт месячную папку, поэтому одна запись не
/// может лежать в двух папках сразу» — эта посылка ложна в двух достижимых
/// сценариях:
///
/// 1. Прерванная миграция: `scripts/migrate-to-month-folders.sh` переносит
///    ПОФАЙЛОВО (`for entry in *`, один `mv` на файл) и на конфликте выходит с
///    кодом 1, не откатывая уже перенесённые члены тройки. После такого
///    прогона `.mic.wav` может остаться в корне, а `.system.wav` — уже уехать
///    в `2026-07/`.
/// 2. Коллизия имён между корнем и месячной папкой: `free_name_pair`
///    (`src/app.rs`) проверяет занятость имени только внутри целевой месячной
///    папки — список файлов корня в неё не попадает. Пока миграция не
///    прогнана, новая запись в ту же минуту с тем же источником, что и старая
///    корневая запись, получит имя БЕЗ суффикса `_2` и совпадёт с ней по основе.
///
/// Ключ только по `base` в обоих случаях схлопнул бы две половинки в одну
/// «полную» запись, чья `folder` бралась бы от первого встреченного файла:
/// «Переименовать» переименовало бы только эту половину, вторая дорожка (и,
/// возможно, `.transcript`) осталась бы под старым именем молча — `rename_
/// recording` вернул бы `Ok`, ничего не сообщив о разрыве. Ключ `(base,
/// folder)` вместо этого честно показывает такую ситуацию как ДВЕ неполные
/// записи — ровно то, чем она и является на диске.
///
/// `BTreeMap` по-прежнему сортирует в первую очередь по `base` — оно первый
/// компонент кортежа, `folder` работает только тайбрейком при совпадении
/// основы. Основа начинается с `YYYY-MM-DD_HH-MM`, так что лексикографический
/// порядок и есть хронологический. Наверх список отдаётся перевёрнутым:
/// свежее сверху.
///
/// `transcripts` — ключи `(основа, папка)` найденных рядом папок
/// `<основа>.transcript`, тем же ключом, что и группировка.
///
/// Папка расшифровки без единой дорожки рядом — не выдумка, а прямое
/// следствие автоочистки старого аудио (см. `retention.rs`): та трогает
/// только `.wav`, `.transcript` не касается никогда, и после неё на диске
/// закономерно остаётся именно такая пара. Раньше это считалось «мусором» и
/// в список не попадало вовсе — теперь это легальное состояние записи, и
/// вторым проходом ниже для него заводится запись с `mic: false, system:
/// false`: показать это честно (в UI — `retention.cleared`, см. `ui/main.js`)
/// можно только если запись вообще есть в списке, а открыть расшифровку и
/// удалить то, что от встречи осталось, — только если у неё есть на что жать.
///
/// Отделено от обхода каталога намеренно: правило склейки — это единственное
/// здесь, что можно сломать незаметно (отсутствие дорожки в паре UI показывает
/// предупреждением, и ошибка в группировке выглядела бы как испорченная запись).
/// Проверять его через `read_dir` значило бы держать в тесте настоящие файлы
/// ради логики, которой файлы не нужны.
///
/// `durations` — длительности из файлов-спутников `<основа>.meta.json`
/// (см. `read_meta`), тем же ключом `(основа, папка)`, что и
/// `transcripts`. Разбор их содержимого сюда не спущен намеренно, по той же
/// причине, что и обход каталога — это чтение файлов, а группировка обязана
/// оставаться чистой функцией, проверяемой без диска.
///
/// Файл-спутник побеждает расчёт по размеру `.wav`, даже когда сам `.wav` на
/// месте: он знает точную длительность записи (секунды от старта до стопа),
/// расчёт по размеру — это только оценка, округлённая вниз до целой секунды и
/// зависящая от того, что дописал `hound` в заголовок. Отсутствие или порча
/// файла-спутника (ключа нет в `durations`) не меняет ничего — остаётся
/// прежний расчёт по размеру, как до этой задачи.
fn group_recordings(
    files: impl IntoIterator<Item = (Option<String>, String, u64)>,
    transcripts: &HashSet<(String, Option<String>)>,
    durations: &HashMap<(String, Option<String>), u32>,
) -> Vec<Recording> {
    let mut found: BTreeMap<(String, Option<String>), Recording> = BTreeMap::new();
    for (folder, file, size) in files {
        let (base, is_mic) = match (file.strip_suffix(".mic.wav"), file.strip_suffix(".system.wav"))
        {
            (Some(b), _) => (b.to_string(), true),
            (_, Some(b)) => (b.to_string(), false),
            // Не наша дорожка — чужой файл в каталоге, не наше дело.
            _ => continue,
        };
        let key = (base.clone(), folder.clone());
        let transcript = transcripts.contains(&key);
        let rec = found.entry(key).or_insert(Recording {
            name: base,
            folder,
            mic: false,
            system: false,
            size: 0,
            transcript,
            transcript_partial: false,
            duration_sec: 0,
            quiet_mic: false,
            recording_now: false,
            mic_muted: false,
        });
        if is_mic {
            rec.mic = true;
        } else {
            rec.system = true;
        }
        rec.size += size;
        // Именно max, а не сумма: дорожки пишутся параллельно, и запись длится
        // столько, сколько длится более полная из них.
        rec.duration_sec = rec.duration_sec.max(duration_sec(size));
    }
    // Второй проход: расшифровки, у которых обеих дорожек уже нет (см. докблок
    // выше). Только `or_insert` — запись с хотя бы одной дорожкой уже создана
    // первым проходом и трогать её здесь незачем.
    for key in transcripts {
        let (base, folder) = key;
        found.entry(key.clone()).or_insert(Recording {
            name: base.clone(),
            folder: folder.clone(),
            mic: false,
            system: false,
            size: 0,
            transcript: true,
            transcript_partial: false,
            duration_sec: 0,
            quiet_mic: false,
            recording_now: false,
            mic_muted: false,
        });
    }
    // Третий проход: файл-спутник побеждает расчёт по размеру — но только для
    // записи, которая уже есть в `found` (хотя бы дорожка или расшифровка).
    // Файл-спутник без единого следа рядом на диске не заводит запись сам —
    // это не его роль, он только уточняет длительность уже существующей.
    for (key, duration) in durations {
        if let Some(rec) = found.get_mut(key) {
            rec.duration_sec = *duration;
        }
    }
    found.into_values().rev().collect()
}

/// Похоже ли имя папки на месячную (`2026-07`).
fn is_month_folder(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 7
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..].iter().all(u8::is_ascii_digit)
}

/// Что нашлось в каталоге записей за один обход.
///
/// Дорожки и папки расшифровок собираются вместе, потому что берутся из одного
/// и того же `read_dir`: второй проход по тому же дереву стоил бы столько же,
/// сколько первый, и мог бы застать каталог уже изменившимся.
#[derive(Default, PartialEq, Debug)]
struct Found {
    /// `(папка, имя файла, размер)` — всё, что лежит файлами.
    files: Vec<(Option<String>, String, u64)>,
    /// `(основа, папка)` записей, у которых рядом есть `<основа>.transcript`.
    transcripts: HashSet<(String, Option<String>)>,
    /// `(основа, папка)` → длительность из `<основа>.meta.json`, если рядом
    /// нашёлся файл-спутник и он разобрался (см. `read_meta`).
    /// Битый или отсутствующий файл просто не попадает сюда — ключа нет,
    /// `group_recordings` откатывается на расчёт по размеру `.wav`.
    durations: HashMap<(String, Option<String>), u32>,
    /// `(основа, папка)` записей, в которых человек выключал микрофон
    /// (`mic_muted_sec > 0` в файле-спутнике).
    mic_muted: HashSet<(String, Option<String>)>,
}

impl Found {
    /// Разобрать файл-спутник один раз и разложить по обоим полям.
    fn add_meta(&mut self, base: &str, folder: Option<&str>, path: &Path) {
        let Some(m) = read_meta(path) else {
            return;
        };
        let key = (base.to_string(), folder.map(str::to_string));
        if m.mic_muted_sec > 0 {
            self.mic_muted.insert(key.clone());
        }
        self.durations.insert(key, m.duration_sec);
    }
}

/// Файлы корня плюс файлы месячных подпапок. Глубина ровно два уровня:
/// предсказуемо и не засасывает чужое дерево, если рядом окажется постороннее.
///
/// Каталоги не пропускаются целиком, как раньше: `<основа>.transcript` — это
/// папка (внутри `.md` и `.txt`, см. `run_transcription`), и другого признака
/// готовой расшифровки на диске нет. Внутрь мы не заходим — имени папки
/// достаточно, чтобы ответить «расшифровка есть».
fn collect_files(root: &Path) -> Result<Found, String> {
    fn read(dir: &Path, folder: Option<&str>, out: &mut Found) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            match e.file_type() {
                Ok(t) if t.is_file() => {
                    if let Some(base) = name.strip_suffix(".meta.json") {
                        out.add_meta(base, folder, &e.path());
                    }
                    out.files.push((
                        folder.map(str::to_string),
                        name,
                        e.metadata().map(|m| m.len()).unwrap_or(0),
                    ));
                }
                Ok(t) if t.is_dir() => {
                    if let Some(base) = name.strip_suffix(".transcript") {
                        out.transcripts
                            .insert((base.to_string(), folder.map(str::to_string)));
                    }
                }
                _ => {}
            }
        }
    }

    let mut out = Found::default();
    let entries = match std::fs::read_dir(root) {
        Ok(e) => e,
        // Каталога нет — записей просто ещё не было. Это не ошибка.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Found::default()),
        Err(e) => return Err(format!("не удалось прочитать {}: {e}", root.display())),
    };
    let mut months: Vec<PathBuf> = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        match e.file_type() {
            Ok(t) if t.is_dir() && is_month_folder(&name) => months.push(e.path()),
            // Расшифровка записи, которая осталась в корне и не переехала в
            // месячную папку, лежит тоже в корне — рядом со своими дорожками.
            Ok(t) if t.is_dir() => {
                if let Some(base) = name.strip_suffix(".transcript") {
                    out.transcripts.insert((base.to_string(), None));
                }
            }
            Ok(t) if t.is_file() => {
                if let Some(base) = name.strip_suffix(".meta.json") {
                    out.add_meta(base, None, &e.path());
                }
                out.files.push((
                    None,
                    name,
                    e.metadata().map(|m| m.len()).unwrap_or(0),
                ));
            }
            _ => {}
        }
    }
    for m in months {
        let folder = m.file_name().map(|n| n.to_string_lossy().into_owned());
        read(&m, folder.as_deref(), &mut out);
    }
    Ok(out)
}

/// Список записей для окна: обход каталога, склейка дорожек в пары и разметка
/// дисбаланса громкости.
///
/// Три шага одной команды, а не три отдельных, и это не одно и то же с точки
/// зрения того, где что тестируется. Обход (`collect_files`) и склейка
/// (`group_recordings`) разделены сознательно — см. их докблоки: это
/// единственная логика здесь, которую можно сломать незаметно, и она чистая,
/// без файлового ввода-вывода, значит проверяется без диска. Разметка
/// дисбаланса, наоборот, СОБРАНА прямо тут, а не вынесена рядом: она читает
/// содержимое файлов через `Cache::quiet_mic`, и утаскивать чтение файлов в чистую
/// функцию значило бы отнять у неё главное свойство — тестируемость без диска.
///
/// Пометка считается только для полных пар (`r.mic && r.system`): одинокая
/// дорожка уже помечена как неполная в UI, второе предупреждение поверх неё
/// ничего не добавит, а чтение файла стоит времени зря.
///
/// `recording_now` заполняется той же сверкой, что и дисбаланс, но без
/// условия на полную пару: запись без системного звука тоже может идти
/// прямо сейчас, и её тоже нельзя ни удалить, ни расшифровать заново.
#[tauri::command]
fn list_recordings(cache: tauri::State<Cache>, status: tauri::State<Status>) -> Result<Vec<Recording>, String> {
    let root = recordings_root();
    let found = collect_files(&root)?;
    let mut list = group_recordings(found.files, &found.transcripts, &found.durations);
    let snapshot = status.snapshot();
    let current = snapshot.current_recording;
    for r in &mut list {
        r.recording_now = current
            .as_ref()
            .is_some_and(|c| Some(c.folder.as_str()) == r.folder.as_deref() && c.base == r.name);
        r.mic_muted = found.mic_muted.contains(&(r.name.clone(), r.folder.clone()));
        let dir = match &r.folder {
            Some(f) => root.join(f),
            None => root.clone(),
        };
        if r.transcript {
            r.transcript_partial = transcript_is_partial(&dir.join(format!("{}.transcript", r.name)));
        }
        // Пометка имеет смысл только для полной пары: одинокая дорожка уже
        // помечена как неполная, и второе предупреждение о ней ничего не добавит.
        // Идущую запись тоже не судим: в первые минуты речи в ней всегда мало,
        // и пометка мигала бы, пока владелец просто ещё не заговорил.
        if !(r.mic && r.system) || r.recording_now {
            continue;
        }
        let md = r
            .transcript
            .then(|| find_transcript_md(&dir.join(format!("{}.transcript", r.name))).ok())
            .flatten();
        // Тишина выключенного микрофона в оценку не идёт: иначе выключение на
        // большую часть встречи давало бы «голос почти не записался» (см.
        // `imbalance::Cache::quiet_mic`). Идущую запись сюда не пускает
        // проверка выше, так что хватает файла-спутника.
        r.quiet_mic = cache.quiet_mic(&dir.join(format!("{}.mic.wav", r.name)), md.as_deref(), r.mic_muted);
    }
    Ok(list)
}

/// Показать каталог в проводнике/Finder.
///
/// Через `explorer.exe` напрямую, без `tauri-plugin-opener`: плагин ради одной
/// строчки тянул бы за собой ещё и права в capabilities.
///
/// Код возврата не проверяется намеренно: `explorer.exe` возвращает 1 даже когда
/// окно успешно открылось. Проверять здесь нечего — либо папка открылась, либо
/// пользователь это увидит сам.
///
/// Общая для обеих команд открытия, чтобы способ открытия и это объяснение
/// жили в одном месте: разъехавшись, они разъедутся молча.
fn reveal(dir: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let mut cmd = std::process::Command::new("explorer.exe");
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    cmd.arg(dir);
    cmd.spawn().map_err(|e| format!("не удалось открыть Finder/проводник: {e}"))?;
    Ok(())
}

/// Открыть каталог записей целиком.
#[tauri::command]
fn open_folder() -> Result<(), String> {
    let dir = recordings_root();
    // Иначе explorer откроет «Документы» вместо пустого несуществующего пути.
    std::fs::create_dir_all(&dir).map_err(|e| format!("не удалось создать {}: {e}", dir.display()))?;
    reveal(&dir)
}

/// Имя, пришедшее из окна, должно быть ровно одним шагом пути.
///
/// Разбором на компоненты, а не поиском `..` подстрокой: подстрока пропустила
/// бы `x/../../y`, а разбор — нет. Ровно один `Component::Normal` означает
/// сразу всё нужное: имя не абсолютное, не корень, не диск (`C:` на Windows),
/// не `.` и не `..`, и разделителей внутри нет.
///
/// Сравнение с исходной строкой нужно потому, что `Path` нормализует на лету:
/// у `"файл/"` компонент один и он `Normal`, но само имя уже с хвостом, и
/// пропускать такое незачем.
fn one_segment(name: &str) -> Result<(), String> {
    let mut parts = Path::new(name).components();
    match (parts.next(), parts.next()) {
        (Some(std::path::Component::Normal(n)), None) if n == std::ffi::OsStr::new(name) => Ok(()),
        _ => Err(format!("«{name}» — не имя внутри каталога записей")),
    }
}

/// Куда ведут пункты «Показать файлы» и «Открыть расшифровку».
///
/// Путь собирается ЗДЕСЬ, из корня записей, и ни один его кусок не приходит
/// готовым: из окна прилетают только имя месячной папки и основа имени записи,
/// а основу человек мог поменять сам — и через «Переименовать», и руками в
/// Finder, где на неё нет вообще никаких правил.
///
/// Папка проверяется не «на плохие символы», а на то, что она месячная
/// (`2026-07`): другого места для записей нет — `collect_files` заходит ровно в
/// такие подпапки и больше никуда, — а семь цифр с дефисом не могут вывести за
/// пределы корня в принципе. Это строже любого чёрного списка и короче.
///
/// Отделено от команды, чтобы проверяться без диска: сборка пути — это ровно
/// то, что здесь можно сломать незаметно, и файлы ей не нужны.
fn recording_dir(
    root: &Path,
    folder: Option<&str>,
    base: &str,
    transcript: bool,
) -> Result<PathBuf, String> {
    // Основа проверяется всегда, а не только когда из неё строят подпапку:
    // правило «всё, что пришло из окна, проверено» держится в голове, а
    // «проверено в одной ветке из двух» — нет.
    one_segment(base)?;
    let mut dir = root.to_path_buf();
    if let Some(f) = folder {
        if !is_month_folder(f) {
            return Err(format!("«{f}» — не месячная папка записей"));
        }
        dir.push(f);
    }
    if transcript {
        dir.push(format!("{base}.transcript"));
    }
    Ok(dir)
}

/// Открыть папку конкретной записи: месячную с дорожками или её расшифровку.
///
/// Несуществующую папку не создаём, в отличие от `open_folder`: пустой корень
/// значит «записей ещё не было», а пустая `<имя>.transcript` — враньё, будто
/// расшифровка есть. Честнее сказать, что открывать нечего.
#[tauri::command]
fn open_recording_folder(
    folder: Option<String>,
    base: String,
    transcript: bool,
) -> Result<(), String> {
    let dir = recording_dir(&recordings_root(), folder.as_deref(), &base, transcript)?;
    if !dir.is_dir() {
        return Err(format!("папки {} нет", dir.display()));
    }
    reveal(&dir)
}

/// Файл расшифровки внутри `<base>.transcript`.
///
/// Ищем по расширению, а не по составленному имени `<base>.md`: `rename.rs`
/// переименовывает саму папку `.transcript` вместе с записью, но не заглядывает
/// внутрь неё — файл там остаётся под ОСНОВОЙ ИМЕНИ НА МОМЕНТ РАСШИФРОВКИ
/// (см. `<out_dir>.join(format!("{base}.md"))` в `run_transcription`). После
/// переименования запроса «дай файл `<новая-основа>.md`» найдёт папку, но не
/// файл внутри неё — и человек увидел бы «нет расшифровки» про запись, у
/// которой она есть.
///
/// Файлов в папке всего два (`.md` и `.txt`, см. `run_transcription`), и лишь
/// один из них — `.md`, так что по расширению найти его можно однозначно.
fn find_transcript_md(dir: &Path) -> Result<PathBuf, String> {
    let entries = std::fs::read_dir(dir)
        .map_err(|e| format!("не удалось прочитать {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("не удалось прочитать {}: {e}", dir.display()))?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("md") {
            return Ok(path);
        }
    }
    Err(format!("в {} нет файла расшифровки", dir.display()))
}

/// Расшифровка в `transcript_dir` частичная — при слиянии не хватило одной
/// из двух дорожек.
///
/// Читаем только первый килобайт файла, а не весь: пометки, которые ищем,
/// `run_transcription` дописывает первой строкой (см. `md = format!("_Дорожка
/// ... не транскрибирована: {e}_\n\n{md}")`), так что они либо в начале
/// файла, либо их там нет вообще. Отсутствующий или нечитаемый файл — не
/// частичная расшифровка, а `false`: `list_recordings` вызывается на каждый
/// обход каталога, и превращать редкую порчу диска в ложную тревогу незачем.
fn transcript_is_partial(transcript_dir: &Path) -> bool {
    let Ok(md) = find_transcript_md(transcript_dir) else {
        return false;
    };
    let Ok(mut file) = std::fs::File::open(&md) else {
        return false;
    };
    let mut buf = [0u8; 1024];
    let n = match std::io::Read::read(&mut file, &mut buf) {
        Ok(n) => n,
        Err(_) => return false,
    };
    let head = String::from_utf8_lossy(&buf[..n]);
    head.lines().any(|line| {
        let l = line.trim_start();
        l.starts_with("_Дорожка владельца не транскрибирована")
            || l.starts_with("_Дорожка собеседников не транскрибирована")
    })
}

/// Абсолютный путь к файлу расшифровки — для кнопки «Скопировать путь к
/// расшифровке» и подписи «Скопировать путь» в самой панели: путь отдаётся
/// текстом, а не открывается, чтобы его можно было вставить в чат или
/// агенту, который сам умеет читать файлы.
#[tauri::command]
fn transcript_path(folder: Option<String>, base: String) -> Result<String, String> {
    let dir = recording_dir(&recordings_root(), folder.as_deref(), &base, true)?;
    let md = find_transcript_md(&dir)?;
    Ok(md.to_string_lossy().into_owned())
}

/// Содержимое файла расшифровки — для панели чтения и «Скопировать текст».
#[tauri::command]
fn read_transcript(folder: Option<String>, base: String) -> Result<String, String> {
    let dir = recording_dir(&recordings_root(), folder.as_deref(), &base, true)?;
    let md = find_transcript_md(&dir)?;
    std::fs::read_to_string(&md).map_err(|e| format!("не удалось прочитать {}: {e}", md.display()))
}

/// Раздвигает или сжимает главное окно по ширине для панели расшифровки.
///
/// Высота и Y не трогаются никогда — панель растит окно только вбок, список
/// слева остаётся ровно 460×640. `x` и `width` уже посчитаны на стороне
/// `ui/main.js` (`ширина_окна`): там же читается текущий монитор и решается,
/// нужно ли сдвинуть окно влево, чтобы не вылезти за его правый край. Здесь —
/// только применение готового кадра.
///
/// На macOS это родной `setFrame:display:animate:` у `NSWindow`
/// (`раздвинуть_кадр_macos`): ни CSS, ни `Window::set_size` анимации не дают
/// — `set_size`/`set_position` всегда мгновенны, а окно — это NSWindow, а не
/// DOM-узел, на который подействовал бы CSS-переход. На остальных платформах
/// падаем на тот же мгновенный `set_size`/`set_position`, которым раньше (до
/// этой команды) двигало окно само `ui/main.js` напрямую через JS API окна.
///
/// `animate` — решение `ui/main.js` по `prefers-reduced-motion`: `false`
/// значит «переставить кадр сразу», без анимации, но тем же вызовом
/// `setFrame:display:animate:`, а не отдельной веткой — так на всех
/// платформах ровно два пути (анимированный/мгновенный), а не три.
///
/// Заодно меняет пределы ширины, которые человек может задать мышью:
/// без панели окно — только список, тянется лишь по высоте (ровно
/// `ШИРИНА_СПИСКА`); с панелью — от `ШИРИНА_С_ПАНЕЛЬЮ` и шире, лишнее место
/// забирает панель (`.pane-tr` в `ui/index.html`).
#[tauri::command]
fn animate_window_width(app: AppHandle, width: f64, x: f64, animate: bool) -> Result<(), String> {
    let w = app
        .get_webview_window("main")
        .ok_or_else(|| "окно main не найдено".to_string())?;
    let с_панелью = width > ШИРИНА_СПИСКА;
    #[cfg(target_os = "macos")]
    {
        let для_потока = w.clone();
        w.run_on_main_thread(move || {
            раздвинуть_кадр_macos(&для_потока, width, x, animate);
            пределы_ширины_macos(&для_потока, с_панелью);
        })
        .map_err(|e| e.to_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = animate;
        // Tauri подрезает окно под новые пределы сразу, поэтому порядок важен:
        // сначала снять тот предел, что мешает новой ширине, потом переставить
        // кадр, потом поставить новый.
        if с_панелью {
            w.set_max_size(None::<tauri::Size>).map_err(|e| e.to_string())?;
        } else {
            w.set_min_size(None::<tauri::Size>).map_err(|e| e.to_string())?;
        }
        переставить_кадр_мгновенно(&w, width, x)?;
        пределы_ширины(&w, с_панелью)
    }
}

/// Ширина главного окна без панели расшифровки — только список. Другой оно
/// без панели не бывает: растянуть его можно лишь по высоте.
const ШИРИНА_СПИСКА: f64 = 460.0;
/// Наименьшая ширина окна с открытой панелью: 460 списка + 540 панели.
/// Шире — можно, лишнее забирает панель.
const ШИРИНА_С_ПАНЕЛЬЮ: f64 = 1000.0;
/// «Без предела» по высоте, когда предел нужен только по ширине.
const БЕЗ_ПРЕДЕЛА: f64 = 100_000.0;

/// Пределы ширины для мыши: без панели — ровно `ШИРИНА_СПИСКА`, с панелью —
/// от `ШИРИНА_С_ПАНЕЛЬЮ` и без верхней границы. Высота свободна всегда.
///
/// На macOS — прямые `setMinSize:`/`setMaxSize:` у `NSWindow`, а не
/// `Window::set_min_size` из Tauri: тот сразу подрезает окно под новый предел,
/// и анимация раздвижения сорвалась бы в прыжок. Сами `NSWindow` пределы
/// кадр не трогают — действуют только на то, что тянет человек. Вызывать с
/// главного потока, по той же причине, что `раздвинуть_кадр_macos`.
#[cfg(target_os = "macos")]
fn пределы_ширины_macos(w: &tauri::WebviewWindow, с_панелью: bool) {
    use objc2::runtime::AnyObject;
    use objc2_core_foundation::CGSize;

    let Ok(указатель) = w.ns_window() else {
        return;
    };
    if указатель.is_null() {
        return;
    }
    let (мин, макс) = if с_панелью {
        (ШИРИНА_С_ПАНЕЛЬЮ, БЕЗ_ПРЕДЕЛА)
    } else {
        (ШИРИНА_СПИСКА, ШИРИНА_СПИСКА)
    };
    unsafe {
        let окно = указатель as *mut AnyObject;
        let было_мин: CGSize = objc2::msg_send![окно, minSize];
        let _: () = objc2::msg_send![окно, setMinSize: CGSize { width: мин, height: было_мин.height }];
        let _: () = objc2::msg_send![окно, setMaxSize: CGSize { width: макс, height: БЕЗ_ПРЕДЕЛА }];
    }
}

/// То же для остальных платформ — через Tauri, который заодно подрезает окно
/// под предел (там раздвижение и так мгновенное, анимации срывать нечего).
#[cfg(not(target_os = "macos"))]
fn пределы_ширины(w: &tauri::WebviewWindow, с_панелью: bool) -> Result<(), String> {
    use tauri::{LogicalSize, Size};
    let (мин, макс) = if с_панелью {
        (ШИРИНА_С_ПАНЕЛЬЮ, None)
    } else {
        (ШИРИНА_СПИСКА, Some(ШИРИНА_СПИСКА))
    };
    w.set_min_size(Some(Size::Logical(LogicalSize { width: мин, height: 0.0 })))
        .map_err(|e| e.to_string())?;
    w.set_max_size(макс.map(|width| Size::Logical(LogicalSize { width, height: БЕЗ_ПРЕДЕЛА })))
        .map_err(|e| e.to_string())
}

/// Читает текущий кадр NSWindow и меняет в нём только ширину и (при нужде) x,
/// одним вызовом `setFrame:display:animate:` — отсюда и анимация, если
/// `animate` истинно: Cocoa анимирует переход между старым и новым кадром
/// сама, шагов подавать не нужно.
///
/// Y и высота берутся из ТЕКУЩЕГО кадра, а не пересчитываются — вот почему
/// верхний край окна остаётся на месте без ручного переворота оси Y: в
/// координатах Cocoa начало координат внизу слева экрана, и «верх остался,
/// где был» здесь означает ровно «Y не менялся», раз высота тоже не меняется.
/// Уехать в сторону мог бы только X — правым краем и клиренсом монитора уже
/// заведует `ширина_окна` в `ui/main.js`, сюда приходит готовое число.
///
/// Указатель `ns_window()` отдан самим tao и живёт всё время жизни окна, окно
/// живёт до конца процесса (объявлено в конфиге, не уничтожается) — тот же
/// довод безопасности, что у `показать_поверх` в `audio.rs`. Вызов обязан
/// идти с главного потока: AppKit не ругается на чужой поток, а убивает
/// процесс, — это гарантирует `run_on_main_thread` у вызывающего.
#[cfg(target_os = "macos")]
fn раздвинуть_кадр_macos(w: &tauri::WebviewWindow, width: f64, x: f64, animate: bool) {
    use objc2::runtime::AnyObject;
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};

    let Ok(указатель) = w.ns_window() else {
        return;
    };
    if указатель.is_null() {
        return;
    }
    unsafe {
        let окно = указатель as *mut AnyObject;
        let текущий: CGRect = objc2::msg_send![окно, frame];
        let цель = CGRect {
            origin: CGPoint {
                x,
                y: текущий.origin.y,
            },
            size: CGSize {
                width,
                height: текущий.size.height,
            },
        };
        let _: () = objc2::msg_send![окно, setFrame: цель, display: true, animate: animate];
    }
}

/// То же самое, но без анимации — единственное, что умеют `Window::set_size`/
/// `set_position` из самого Tauri. Используется на не-macOS платформах и
/// раньше жило прямо в `ui/main.js` (прямые вызовы JS API окна); переехало
/// сюда вместе с macOS-веткой, чтобы `animate_window_width` была одной точкой
/// входа для обеих, а не двумя путями с разной логикой на разных концах моста.
#[cfg(not(target_os = "macos"))]
fn переставить_кадр_мгновенно(w: &tauri::WebviewWindow, width: f64, x: f64) -> Result<(), String> {
    let коэфф = w.scale_factor().map_err(|e| e.to_string())?;
    let высота = w
        .inner_size()
        .map_err(|e| e.to_string())?
        .to_logical::<f64>(коэфф)
        .height;
    let y = w
        .outer_position()
        .map_err(|e| e.to_string())?
        .to_logical::<f64>(коэфф)
        .y;
    w.set_size(tauri::Size::Logical(tauri::LogicalSize { width, height: высота }))
        .map_err(|e| e.to_string())?;
    w.set_position(tauri::Position::Logical(tauri::LogicalPosition { x, y }))
        .map_err(|e| e.to_string())
}

/// Открыть раздел настроек, где выдают разрешение на захват системного звука.
///
/// Тем же способом, что `open_folder`, и по той же причине: одна строка вместо
/// плагина с правами в capabilities.
///
/// Раздел — «Запись экрана и звука» (`Privacy_ScreenCapture`): Process Tap
/// живёт именно там, хотя usage description у него свой
/// (`NSAudioCaptureUsageDescription`). Отдельного якоря под захват звука в
/// схеме `x-apple.systempreferences` нет.
///
/// Кнопка нужна не для красоты: путь до этого переключателя человек по памяти
/// не наберёт, а предупреждение, которое говорит «разрешите в настройках» и не
/// показывает где, перекладывает поиск на того, кто и так уже споткнулся.
#[cfg(target_os = "macos")]
#[tauri::command]
fn open_privacy_settings() -> Result<(), String> {
    std::process::Command::new("open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")
        .spawn()
        .map_err(|e| format!("не удалось открыть Системные настройки: {e}"))?;
    Ok(())
}

/// На Windows этой кнопки нет — как нет и разрешения, которое она открывает:
/// WASAPI loopback его не требует. Команда существует только затем, чтобы
/// `invoke` из общего `main.js` не падал в ненайденную команду.
#[cfg(not(target_os = "macos"))]
#[tauri::command]
fn open_privacy_settings() -> Result<(), String> {
    Ok(())
}

/// Открыть страницу репозитория в браузере по умолчанию.
///
/// Тем же способом, что `open_folder`: `explorer.exe`/`open` открывают не
/// только пути, но и произвольный URL — заводить `tauri-plugin-opener` ради
/// одной ссылки в подвале окна незачем. Ссылка нужна не для красоты: человек,
/// которому переслали голый `.exe`/`.dmg` без сопроводительного текста, иначе
/// не узнает, откуда взять новую версию или куда написать про баг.
const REPOSITORY_URL: &str = "https://github.com/mmaximov97/meeting-recorder";

#[tauri::command]
fn open_repository() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let mut cmd = std::process::Command::new("explorer.exe");
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    cmd.arg(REPOSITORY_URL);
    cmd.spawn().map_err(|e| format!("не удалось открыть браузер: {e}"))?;
    Ok(())
}

/// Открыть произвольную внешнюю ссылку — тем же способом, что `open_repository`,
/// но параметризованно: экран «о разработчиках» ведёт на несколько разных
/// адресов (почта, LinkedIn, личный сайт, GitHub), заводить отдельную команду
/// на каждый незачем.
///
/// Схема ограничена явным списком (`http`/`https`/`mailto`) — это ровно то,
/// что нужно ссылкам на этих экранах; разрешить фронтенду открыть что угодно
/// значило бы доверять ему больше, чем он того заслуживает.
#[tauri::command]
fn open_url(url: String) -> Result<(), String> {
    let разрешена = url.starts_with("https://") || url.starts_with("http://") || url.starts_with("mailto:");
    if !разрешена {
        return Err(format!("недопустимая ссылка: {url}"));
    }
    #[cfg(target_os = "windows")]
    let mut cmd = std::process::Command::new("explorer.exe");
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    cmd.arg(&url);
    cmd.spawn().map_err(|e| format!("не удалось открыть браузер: {e}"))?;
    Ok(())
}

/// Доступные микрофоны для выпадашки: идентификатор и что показать.
///
/// `InputDevice` уже `Serialize`? Нет — он в ядре, где serde не подключён.
/// Поэтому здесь своя DTO: тащить serde в ядро ради одной структуры значило бы
/// расширить его зависимости под нужду GUI.
#[derive(serde::Serialize)]
struct MicDevice {
    id: String,
    name: String,
}

#[tauri::command]
fn list_mic_devices() -> Result<Vec<MicDevice>, String> {
    Ok(meeting_recorder::capture::list_input_devices()
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|d| MicDevice {
            id: d.id,
            name: d.name,
        })
        .collect())
}

#[tauri::command]
fn get_config(app: AppHandle) -> Config {
    Config::load(&app)
}

/// Переименовать запись. `folder` — месячная папка или `None` для корня.
#[tauri::command]
fn rename_recording(
    folder: Option<String>,
    base: String,
    new_tail: String,
) -> Result<String, String> {
    let dir = match folder {
        Some(f) => recordings_root().join(f),
        None => recordings_root(),
    };
    rename::rename_recording(&dir, &base, &new_tail)
}

/// Удалить запись целиком: обе дорожки и папку расшифровки — в корзину, не
/// насовсем (см. `delete.rs`).
///
/// Путь собирается через `recording_dir`, а не прямым `join`, как у
/// `rename_recording`: удаление необратимее переименования (пусть и с
/// корзиной как страховкой), и лишняя проверка «`folder` — действительно
/// месячная папка, `base` — действительно один сегмент пути» здесь дешевле,
/// чем в rename.
///
/// Отказ на занятой записи — раньше проверки существования на диске: идущую
/// запись или расшифровку нельзя трогать, даже если бы файлы уже как-то
/// пропали.
#[tauri::command]
fn delete_recording(
    folder: Option<String>,
    base: String,
    status: tauri::State<Status>,
    queue: tauri::State<TranscribeQueue>,
) -> Result<(), String> {
    if recording_busy(&status, &queue, folder.as_deref(), &base) {
        return Err(format!("«{base}» сейчас занята — идёт запись или расшифровка"));
    }
    let dir = recording_dir(&recordings_root(), folder.as_deref(), &base, false)?;
    delete::delete_recording(&dir, &base)
}

/// `id: None` — вернуться на системный дефолт.
///
/// Имя приходит вместе с идентификатором и сохраняется рядом: когда устройства
/// не окажется в системе, показать пользователю будет нечего, кроме него.
#[tauri::command]
fn set_mic_device(
    id: Option<String>,
    name: Option<String>,
    state: tauri::State<Cmd>,
    app: AppHandle,
) -> Result<(), String> {
    let mut cfg = Config::load(&app);
    cfg.mic_device_id = id;
    cfg.mic_device_name = name;
    cfg.save(&app)?;
    state
        .send(Ctl::SetMicDevice(cfg.choice()))
        .inspect_err(|_| status::fatal(&app, status::DEAD.to_string()))
}

/// `language: "system" | "ru" | "en"`. Сохраняет выбор, переключает
/// действующий язык на процесс и перерисовывает трей — единственную часть
/// GUI, которую webview не умеет перекрасить сам.
///
/// Остального интерфейса эта команда не касается: перерисовать окно —
/// работа фронтенда (см. `ui/main.js`), у него для этого есть свежий словарь
/// и `applyStatic()`.
#[tauri::command]
fn set_language(language: Option<String>, app: AppHandle) -> Result<(), String> {
    let mut cfg = Config::load(&app);
    cfg.language = language;
    cfg.save(&app)?;
    let lang = i18n::effective_lang(cfg.language.as_deref());
    app.state::<i18n::ActiveLang>().set(lang);
    tray::refresh_texts(&app);
    calendar::invalidate_menu(&app);
    Ok(())
}

/// `theme: "system" | "light" | "dark"`. Только сохраняет выбор — в отличие
/// от `set_language`, тему не нужно ни разбирать в действующее значение (это
/// решает CSS через `data-theme`/`prefers-color-scheme`), ни трогать трей:
/// это выбор темы приложения, а иконка трея шаблонная и красится системой
/// сама (см. `tray.rs`) — они независимы намеренно.
#[tauri::command]
fn set_theme(theme: Option<String>, app: AppHandle) -> Result<(), String> {
    let mut cfg = Config::load(&app);
    cfg.theme = theme;
    cfg.save(&app)
}

/// `days: None` — никогда не чистить (см. докблок поля в `config.rs`). Только
/// сохраняет выбор: расписание уже крутится своим циклом (`spawn_retention_worker`)
/// и на следующем тике сам перечитает конфиг — второй запуск отсюда не нужен,
/// а был бы вторым источником «когда чистить в следующий раз».
#[tauri::command]
fn set_audio_retention(days: Option<u32>, app: AppHandle) -> Result<(), String> {
    let mut cfg = Config::load(&app);
    cfg.audio_retention_days = days;
    cfg.save(&app)
}

#[tauri::command]
fn set_transcribe_config(
    gateway_url: Option<String>,
    api_key: Option<String>,
    app: AppHandle,
) -> Result<(), String> {
    let mut cfg = Config::load(&app);
    cfg.stt_gateway_url = gateway_url;
    cfg.stt_api_key = api_key;
    cfg.save(&app)
}

/// `mode: "server" | "local"`. Только сохраняет выбор — тем же принципом,
/// что и `set_theme`: разбор строки в действующий режим решает
/// `transcribe::effective_mode`, а не эта команда.
#[tauri::command]
fn set_transcribe_mode(mode: Option<String>, app: AppHandle) -> Result<(), String> {
    let mut cfg = Config::load(&app);
    cfg.transcribe_mode = mode;
    cfg.save(&app)
}

/// Что умеет запись экрана на этой системе и есть ли уже разрешение.
#[tauri::command]
fn get_screen_support() -> serde_json::Value {
    let s = meeting_recorder::screen::support();
    serde_json::json!({
        "window": s.window,
        "screen": s.screen,
        "reason": s.reason,
        "permission": meeting_recorder::screen::has_permission(),
    })
}

/// `mode: "off" | "window" | "screen"`; `app_id`/`app_name` — для «окна»,
/// `None` — подбирать звонилку самим. Только сохраняет: рабочий поток
/// (`screen.rs`) читает конфиг на старте каждой записи, идущую не трогает.
#[tauri::command]
fn set_screen_mode(
    mode: Option<String>,
    app_id: Option<String>,
    app_name: Option<String>,
    app: AppHandle,
) -> Result<(), String> {
    let mut cfg = Config::load(&app);
    cfg.screen_mode = mode;
    cfg.screen_app_id = app_id;
    cfg.screen_app_name = app_name;
    cfg.save(&app)
}

/// Спросить разрешение сразу при включении режима, а не на первой встрече.
/// `true` — разрешение уже действует. На macOS после первого «Разрешить»
/// оно начинает действовать только с перезапуска — это `false`, и окно
/// объясняет, что делать.
#[tauri::command]
fn request_screen_permission() -> bool {
    meeting_recorder::screen::has_permission() || meeting_recorder::screen::request_permission()
}

/// Открыть «Запись экрана» в Системных настройках.
#[tauri::command]
fn open_screen_privacy() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    std::process::Command::new("open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Приложения с окнами на экране. `async` и `spawn_blocking` — не украшение:
/// синхронная команда Tauri выполняется на главном потоке, а ScreenCaptureKit
/// отвечает асинхронно и мог бы держать окно до пяти секунд.
#[tauri::command]
async fn list_screen_apps() -> Result<Vec<serde_json::Value>, String> {
    let apps = tauri::async_runtime::spawn_blocking(meeting_recorder::screen::list_apps)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    Ok(apps
        .into_iter()
        .map(|a| serde_json::json!({ "id": a.id, "name": a.name }))
        .collect())
}

/// Окна и мониторы для меню выбора источника. `thumbs` — снять миниатюры
/// (меню ждёт их не дольше ~1 с, не успевшие — `null`). `async` +
/// `spawn_blocking` — по той же причине, что у `list_screen_apps`.
/// Ошибка — короткий код (`permission`, `unsupported`, `failed`).
#[tauri::command]
async fn list_screen_sources(thumbs: bool) -> Result<serde_json::Value, String> {
    let s = tauri::async_runtime::spawn_blocking(move || meeting_recorder::screen::list_sources(thumbs))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| {
            log::warn!("список окон для записи экрана: {e}");
            screen::why(&e).to_string()
        })?;
    let windows: Vec<_> = s
        .windows
        .into_iter()
        .map(|w| {
            serde_json::json!({
                "id": w.id,
                "appId": w.app_id,
                "appName": w.app_name,
                "title": w.title,
                "displayId": w.display_id,
                "thumb": w.thumb,
                "icon": w.icon,
            })
        })
        .collect();
    let displays: Vec<_> = s
        .displays
        .into_iter()
        .map(|d| serde_json::json!({ "id": d.id, "name": d.name, "main": d.main, "thumb": d.thumb }))
        .collect();
    Ok(serde_json::json!({ "windows": windows, "displays": displays, "meetingApp": s.meeting_app }))
}

/// Сохранить выбор источника и, если запись идёт, сразу применить его.
/// `mode: "off" | "meeting" | "window" | "screen"`. Поля пишутся только свои:
/// выбор окна не стирается, когда человек переключился на «Экран», и
/// вернувшись, он найдёт своё окно.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
fn set_screen_source(
    mode: String,
    window_id: Option<u32>,
    app_id: Option<String>,
    app_name: Option<String>,
    window_title: Option<String>,
    display_id: Option<u32>,
    display_name: Option<String>,
    app: AppHandle,
) -> Result<(), String> {
    let mut cfg = Config::load(&app);
    match mode.as_str() {
        "off" | "meeting" => {}
        "window" => {
            let Some(id) = window_id else { return Err("window_id".into()) };
            cfg.screen_window_id = Some(id);
            cfg.screen_app_id = app_id;
            cfg.screen_app_name = app_name;
            cfg.screen_window_title = window_title;
        }
        "screen" => {
            cfg.screen_display_id = display_id;
            cfg.screen_display_name = display_name;
        }
        _ => return Err("mode".into()),
    }
    cfg.screen_mode = Some(mode);
    cfg.save(&app)?;
    screen::apply_source();
    Ok(())
}

/// Показывать ли окна MeetRec на записи всего экрана. Идёт запись экрана —
/// применяется сразу.
#[tauri::command]
fn set_screen_hide_self(hide: bool, app: AppHandle) -> Result<(), String> {
    let mut cfg = Config::load(&app);
    cfg.screen_hide_self = Some(hide);
    cfg.save(&app)?;
    if cfg.screen_mode() == meeting_recorder::screen::ScreenMode::Screen {
        screen::apply_source();
    }
    Ok(())
}

/// Выбор источника, как его понимает запись (старое `"window"` без окна —
/// `"meeting"`), и что умеет система.
#[tauri::command]
fn get_screen_settings(app: AppHandle) -> serde_json::Value {
    let cfg = Config::load(&app);
    let s = meeting_recorder::screen::support();
    serde_json::json!({
        "mode": cfg.screen_mode().as_str(),
        "windowId": cfg.screen_window_id,
        "appId": cfg.screen_app_id,
        "appName": cfg.screen_app_name,
        "windowTitle": cfg.screen_window_title,
        "displayId": cfg.screen_display_id,
        "displayName": cfg.screen_display_name,
        "hideSelf": cfg.screen_hide_self(),
        "support": { "window": s.window, "screen": s.screen, "reason": s.reason },
        "permission": meeting_recorder::screen::has_permission(),
    })
}

/// Последнее событие `screen` — для пульта после перезагрузки окна. `null` —
/// с запуска приложения запись экрана не начиналась.
#[tauri::command]
fn get_screen_status() -> Option<screen::ScreenEvent> {
    screen::status()
}

/// Тип сервера расшифровки: `"gateway"` — шлюз selfhost-ai-lab, `"whisper_cpp"`
/// — whisper-server. Только сохраняет выбор: развилка читает конфиг при
/// каждой расшифровке (`run_transcription`), второй источник правды не нужен.
#[tauri::command]
fn set_transcribe_server(kind: Option<String>, app: AppHandle) -> Result<(), String> {
    let mut cfg = Config::load(&app);
    cfg.transcribe_server = kind;
    cfg.save(&app)
}

/// Включить или выключить расшифровку звонков Meet по ходу записи.
#[tauri::command]
fn set_live_meet(on: bool, app: AppHandle) -> Result<(), String> {
    let mut cfg = Config::load(&app);
    cfg.live_meet = Some(on);
    cfg.save(&app)
}

/// Состояние модели локальной расшифровки — по факту на диске и на диске
/// свободного места, не по памяти между вызовами: окно настроек могли
/// закрыть и открыть заново, скачивание могли прервать снаружи.
#[tauri::command]
fn local_model_status(app: AppHandle) -> Result<serde_json::Value, String> {
    let dir = local::resolve_models_dir(&app)?;
    if local::is_downloaded(&dir) {
        return Ok(serde_json::json!({ "state": "ready", "size": local::MODEL.size_bytes }));
    }
    match local::check_space(&dir) {
        Some(local::SpaceCheck::NotEnough { need, free }) => {
            Ok(serde_json::json!({ "state": "no_space", "need": need, "free": free }))
        }
        _ => Ok(serde_json::json!({ "state": "missing", "size": local::MODEL.size_bytes })),
    }
}

/// Ставит скачивание в фон и возвращается сразу — ход дела приходит
/// событиями `local-model-progress`/`local-model-done`/`local-model-error`
/// (см. `local::download_model`), тем же приёмом, что расшифровка на шлюзе
/// шлёт `transcribe-progress`/`transcribe-done`/`transcribe-error`.
#[tauri::command]
fn local_model_download(app: AppHandle) -> Result<(), String> {
    let dir = local::resolve_models_dir(&app)?;
    tauri::async_runtime::spawn(async move {
        if let Err(e) = local::download_model(&app, &dir).await {
            let _ = app.emit("local-model-error", local::error_payload(&e));
        } else {
            let _ = app.emit("local-model-done", ());
        }
    });
    Ok(())
}

#[tauri::command]
fn local_model_remove(app: AppHandle) -> Result<(), String> {
    let dir = local::resolve_models_dir(&app)?;
    local::remove_model(&dir).map_err(|e| format!("не удалось удалить модель: {e}"))
}

/// Включить/выключить проверку микрофона.
///
/// Отвечает СРАЗУ, не дожидаясь, пока аудио-поток на следующем тике разберёт
/// канал (см. докблок `audio::MonitorEpoch`) — иначе кнопка на секунды
/// зависала бы disabled. Возвращает номер эпохи, который получится ПОСЛЕ
/// применения этой команды: `epoch` читается уже после отправки в канал, а
/// применяет её обработчик `Ctl::Monitor` в `audio::drain_ctl` строго по
/// очереди следом за уже применёнными — поэтому «текущее значение + 1» и есть
/// нижняя граница будущего результата, не завышенная ни при каких раскладах.
/// `ui/main.js` запоминает это число и игнорирует поле `monitoring` у
/// событий `levels` со эпохой меньше него.
#[tauri::command]
fn set_monitor(
    on: bool,
    state: tauri::State<Cmd>,
    epoch: tauri::State<MonitorEpochState>,
    app: AppHandle,
) -> Result<u64, String> {
    state
        .send(Ctl::Monitor(on))
        .inspect_err(|_| status::fatal(&app, status::DEAD.to_string()))?;
    Ok(epoch.0.load(Ordering::SeqCst) + 1)
}

/// Выключить/включить микрофон в идущей записи — кнопка в окне.
///
/// Ответа о результате нет намеренно: вне записи команда просто не
/// применяется (см. `App::set_mic_muted`), а настоящее состояние окно узнаёт
/// событием `mic-muted` — тем же, что приходит и после переключения из трея.
#[tauri::command]
fn set_mic_muted(muted: bool, state: tauri::State<Cmd>, app: AppHandle) -> Result<(), String> {
    state
        .send(Ctl::SetMicMuted(muted))
        .inspect_err(|_| status::fatal(&app, status::DEAD.to_string()))
}

/// На вопрос «вы говорите при выключенном микрофоне?» ответили «нет» —
/// смахнули плашку. Не спрашивать ближайшие минуты.
#[tauri::command]
fn decline_unmute_question(state: tauri::State<Cmd>, app: AppHandle) -> Result<(), String> {
    state
        .send(Ctl::DeclineUnmuteQuestion)
        .inspect_err(|_| status::fatal(&app, status::DEAD.to_string()))
}

fn emit_transcribe_progress(app: &AppHandle, folder: &Option<String>, base: &str, stage: &str) {
    let _ = app.emit(
        "transcribe-progress",
        serde_json::json!({ "folder": folder, "base": base, "stage": stage }),
    );
}

fn emit_transcribe_done(app: &AppHandle, folder: &Option<String>, base: &str) {
    let _ = app.emit("transcribe-done", serde_json::json!({ "folder": folder, "base": base }));
}

fn emit_transcribe_error(app: &AppHandle, folder: &Option<String>, base: &str, message: &str) {
    let _ = app.emit(
        "transcribe-error",
        serde_json::json!({ "folder": folder, "base": base, "message": message }),
    );
}

/// Отмена — отдельное событие, а не `transcribe-error`.
///
/// Ошибка и отмена выглядят на экране по-разному и должны выглядеть
/// по-разному: ошибку человек не просил, её показывают красным и предлагают
/// повторить, а отмену он только что нажал сам — извиняться за неё не за что.
fn emit_transcribe_cancelled(app: &AppHandle, folder: &Option<String>, base: &str) {
    let _ = app.emit("transcribe-cancelled", serde_json::json!({ "folder": folder, "base": base }));
}

/// Какая из двух дорожек сейчас в работе — на шлюзе или на whisper-сервере.
///
/// Отдельным событием, а не полем в `stage`: строка стадии уже перегружена
/// форматом `queued:N`, и второй раз этого делать не стоит — разбор в
/// `ui/main.js` пришлось бы усложнять ради того, что к стадии отношения не имеет.
fn emit_transcribe_track(app: &AppHandle, folder: &Option<String>, base: &str, track: &str) {
    let _ = app.emit(
        "transcribe-track",
        serde_json::json!({ "folder": folder, "base": base, "track": track }),
    );
}

/// Ставит запись в очередь и возвращается сразу — саму транскрипцию проводит
/// `spawn_transcribe_worker`. Позиция > 1 значит «уже что-то обрабатывается
/// или ждёт впереди» — шлём её в UI тем же событием `transcribe-progress`,
/// которым `run_transcription` шлёт стадии, чтобы фронтенду не нужен был
/// отдельный тип состояния под «в очереди» и «обрабатывается».
#[tauri::command]
fn transcribe_recording(
    folder: Option<String>,
    base: String,
    app: AppHandle,
    queue: tauri::State<'_, TranscribeQueue>,
) -> Result<(), String> {
    let _ = queue;
    поставить_на_расшифровку(&app, folder, base)
}

/// Поставить запись в очередь расшифровки. Общая для кнопки и для
/// `live::finish`, который досчитывает звонок Meet сам, без кнопки.
fn поставить_на_расшифровку(app: &AppHandle, folder: Option<String>, base: String) -> Result<(), String> {
    let queue = app.state::<TranscribeQueue>();
    let position = queue.enqueue(QueueItem { folder: folder.clone(), base: base.clone() })?;
    if position > 1 {
        emit_transcribe_progress(app, &folder, &base, &format!("queued:{position}"));
    }
    Ok(())
}

/// Снять запись с расшифровки: и стоящую в очереди, и идущую прямо сейчас.
///
/// Отсутствие записи в очереди — не ошибка: между тем, как человек открыл
/// меню, и тем, как нажал «Отменить», расшифровка могла спокойно закончиться.
/// Вернуть здесь `Err` значило бы показать красное сообщение о том, что всё в
/// порядке.
#[tauri::command]
fn cancel_transcription(
    folder: Option<String>,
    base: String,
    app: AppHandle,
    queue: tauri::State<'_, TranscribeQueue>,
) -> Result<(), String> {
    let item = QueueItem { folder: folder.clone(), base: base.clone() };
    match queue.cancel(&item)? {
        // Об идущей объявит воркер, когда она действительно остановится:
        // скажи мы это отсюда, «отменено» появилось бы на экране раньше, чем
        // расшифровка перестала писать файлы.
        Cancelled::Stopped(jobs) => {
            // Задача на шлюзе живёт своей жизнью и держит GPU: воркер там
            // работает с concurrency: 1, и пока брошенная задача не погашена,
            // следующая в НАШЕЙ очереди не двинется. Гасим её явно.
            //
            // `jobs` пришли вместе с исходом `cancel()`, а не отдельным
            // вызовом следом: `cancel()` уже разбудил воркер отправкой в
            // `oneshot`, и раздельный второй захват лока мог бы опоздать за
            // `finish_front()`, которая тот же `jobs` чистит.
            if !jobs.is_empty() {
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    let cfg = Config::load(&app);
                    let (Some(url), Some(key)) = (cfg.stt_gateway_url, cfg.stt_api_key) else {
                        return;
                    };
                    let url = url.trim().trim_end_matches('/').to_string();
                    let Ok(client) = reqwest::Client::builder().build() else {
                        return;
                    };
                    for job in jobs {
                        // Неудача не всплывает на экран: локальная отмена уже
                        // сработала, и красное сообщение о чужой сети поверх
                        // собственного успешного действия только пугает.
                        if let Err(e) = transcribe::cancel_job(&client, &url, key.trim(), &job).await {
                            log::warn!("не удалось погасить задачу {job} на шлюзе: {e}");
                        }
                    }
                });
            }
        }
        Cancelled::Unknown => {}
        Cancelled::Dropped(moved) => {
            emit_transcribe_cancelled(&app, &folder, &base);
            for (position, next) in moved {
                emit_transcribe_progress(&app, &next.folder, &next.base, &format!("queued:{position}"));
            }
        }
    }
    Ok(())
}

/// Значения берутся владением, а не ссылками: расшифровка живёт в `select!`
/// вместе с каналом отмены и не может одалживать ничего у цикла воркера.
async fn run_transcription(folder: Option<String>, base: String, app: AppHandle) -> Result<(), String> {
    let (folder, base, app) = (&folder, base.as_str(), &app);
    let cfg = Config::load(app);
    let mode = transcribe::effective_mode(cfg.transcribe_mode.as_deref(), cfg.transcribe_server.as_deref());

    let dir = match folder {
        Some(f) => recordings_root().join(f),
        None => recordings_root(),
    };
    let mic_path = dir.join(format!("{base}.mic.wav"));
    let sys_path = dir.join(format!("{base}.system.wav"));

    let client = match reqwest::Client::builder().build() {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("не удалось создать HTTP-клиент: {e}");
            emit_transcribe_error(app, folder, base, &msg);
            return Err(msg);
        }
    };

    // Локальный режим идёт тем же путём, что и серверный: обе дорожки, слияние,
    // запись файлов. Разница ровно одна — где считается расшифровка, — и она
    // спрятана в развилке `transcribe::transcribe_track`.
    //
    // Раньше здесь стоял ранний выход: он звал `transcribe_track` один раз и
    // делал `.expect_err`, опираясь на то, что движок не подключён и функция
    // всегда возвращает `local.notWired`. Это ломало обещание из докблока
    // `local::transcribe_local` — «менять код в `main.rs` не придётся, только
    // тело этой функции»: первая же удачная локальная расшифровка роняла бы
    // процесс паникой вместо того, чтобы отдать текст.
    let (url, key) = match параметры_сервера(mode, cfg.stt_gateway_url, cfg.stt_api_key) {
        Ok(pair) => pair,
        Err(msg) => {
            emit_transcribe_error(app, folder, base, msg);
            return Err(msg.to_string());
        }
    };
    // Дорожки ПО ОЧЕРЕДИ, а не через join!.
    //
    // Ускорения параллельность не давала никогда: воркер шлюза работает с
    // concurrency: 1 и всё равно выстраивает задачи друг за другом. Зато
    // клиентские часы у обеих тикали одновременно, и вторая дорожка тратила
    // свой бюджет ожидания, стоя в чужой очереди, — ровно поэтому часовые
    // встречи не доезжали. См. docs/2026-08-27-...-design.md, раздел 2.
    let queue = app.state::<TranscribeQueue>();
    // Звонок Meet, часть которого расшифрована по ходу записи (`live.rs`):
    // досчитать остаётся хвост. Забираются один раз, «Расшифровать заново»
    // идёт целиком.
    let parts = app.state::<live::LiveParts>().take(folder, base).filter(|p| p.chunks > 0 && !p.broken);
    let (mic_done, sys_done, cut, n) = match parts {
        Some(p) => {
            log::info!("{base}: {} кусков готово по ходу записи, досчитываю хвост", p.chunks);
            (Some(p.mic), Some(p.sys), p.cut, p.chunks + 1)
        }
        None => (None, None, 0, 0),
    };

    emit_transcribe_track(app, folder, base, "mic");
    let mic_res = дорожка_с_кусками(
        mode, &client, &url, &key, &mic_path, transcribe::Label::Owner, mic_done, cut, n, &*queue, app, folder, base,
    )
    .await;
    emit_transcribe_track(app, folder, base, "system");
    let sys_res = дорожка_с_кусками(
        mode, &client, &url, &key, &sys_path, transcribe::Label::Others, sys_done, cut, n, &*queue, app, folder, base,
    )
    .await;

    let (mic, mic_err) = match mic_res {
        Ok(r) => (Some(r), None),
        Err(e) => (None, Some(e.to_string())),
    };
    let (sys, sys_err) = match sys_res {
        Ok(r) => (Some(r), None),
        Err(e) => (None, Some(e.to_string())),
    };

    if mic.is_none() && sys.is_none() {
        let msg = сообщение_обеих_неудач(
            mic_err.as_deref().unwrap_or("?"),
            sys_err.as_deref().unwrap_or("?"),
        );
        emit_transcribe_error(app, folder, base, &msg);
        return Err(msg);
    }

    emit_transcribe_progress(app, folder, base, "merging");
    let mut mic = mic.unwrap_or_default();
    let mut sys = sys.unwrap_or_default();
    // Без наушников микрофон слышит собеседников из динамиков, и их слова
    // выходили репликами владельца (см. `echo.rs`).
    let повторы = echo::drop_echo(&mut mic, &sys);
    if повторы > 0 {
        log::info!("{base}: из дорожки микрофона убрано {повторы} повторов речи собеседников");
    }
    // Пока свой микрофон в Meet выключен, в звонок ничего не уходит. Повторы,
    // которые `echo.rs` не узнал (искажены до неузнаваемости), остаются как
    // раз здесь (см. `meet_names::drop_muted`).
    if let Some(n) = meet_names::drop_muted_speech(&dir.join(format!("{base}.meta.json")), &mic_path, &mut mic) {
        log::info!("{base}: из дорожки микрофона убрано {n} реплик при выключенном микрофоне Meet");
    }
    // Имена собеседников из Google Meet, если расширение что-то видело в
    // секунды этой записи (см. `meet_names.rs`). Нет — «Собеседники (N)».
    if let Some(named) = meet_names::name_others(&dir.join(format!("{base}.meta.json")), &sys_path, &mut sys) {
        log::info!("{base}: имена из Google Meet у {named} из {} реплик", sys.segments.len());
    }
    let mut md = transcribe::merge_markdown(&mic, &sys);
    // Частичный отказ — не теряем то, что получилось, но явно помечаем,
    // какая дорожка не удалась (см. Global Constraints и дизайн).
    if let Some(e) = &mic_err {
        md = format!("_Дорожка владельца не транскрибирована: {e}_\n\n{md}");
    }
    if let Some(e) = &sys_err {
        md = format!("_Дорожка собеседников не транскрибирована: {e}_\n\n{md}");
    }
    let mut txt = transcribe::merge_plain(&mic, &sys);
    if let Some(e) = &mic_err {
        txt = format!("[Дорожка владельца не транскрибирована: {e}]\n\n{txt}");
    }
    if let Some(e) = &sys_err {
        txt = format!("[Дорожка собеседников не транскрибирована: {e}]\n\n{txt}");
    }

    let out_dir = dir.join(format!("{base}.transcript"));
    if let Err(e) = std::fs::create_dir_all(&out_dir) {
        let msg = e.to_string();
        emit_transcribe_error(app, folder, base, &msg);
        return Err(msg);
    }
    if let Err(e) = std::fs::write(out_dir.join(format!("{base}.md")), &md) {
        let msg = e.to_string();
        emit_transcribe_error(app, folder, base, &msg);
        return Err(msg);
    }
    if let Err(e) = std::fs::write(out_dir.join(format!("{base}.txt")), &txt) {
        let msg = e.to_string();
        emit_transcribe_error(app, folder, base, &msg);
        return Err(msg);
    }

    emit_transcribe_done(app, folder, base);
    Ok(())
}

/// Адрес и ключ для выбранного режима, уже вычищенные.
///
/// `Gateway` требует и адрес, и ключ. `WhisperCpp` — только адрес: ключа у
/// whisper-server нет, введённый по привычке игнорируется, а не уезжает в
/// запрос. `Local` не ходит никуда — пустые строки, которые дальше по коду
/// никто не читает. Хвостовой `/` срезается здесь, потому что путь
/// (`/v1/...` у шлюза, `/inference` у whisper-server) дописывает клиент.
fn параметры_сервера(
    mode: transcribe::Mode,
    url: Option<String>,
    key: Option<String>,
) -> Result<(String, String), &'static str> {
    let чистый_адрес = url
        .map(|u| u.trim().trim_end_matches('/').to_string())
        .filter(|u| !u.is_empty());
    let чистый_ключ = key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty());
    match mode {
        transcribe::Mode::Local => Ok((String::new(), String::new())),
        transcribe::Mode::WhisperCpp => match чистый_адрес {
            Some(u) => Ok((u, String::new())),
            None => Err("настройте адрес whisper-сервера"),
        },
        transcribe::Mode::Gateway => match (чистый_адрес, чистый_ключ) {
            (Some(u), Some(k)) => Ok((u, k)),
            _ => Err("настройте URL и ключ шлюза"),
        },
    }
}

/// Что показать, когда не удалась ни одна дорожка.
///
/// Одинаковые половины склеивать нельзя: в локальном режиме без подключённого
/// движка обе дорожки возвращают один и тот же ключ словаря
/// (`local.notWired`), и интерфейс переводит его как есть — см. докблок
/// `local::LocalError`. Склейка «обе дорожки не удались — мик: …; система: …»
/// ключом уже не является и до перевода не доживёт: на экране оказалась бы
/// сырая строка вместо фразы.
fn сообщение_обеих_неудач(mic_err: &str, sys_err: &str) -> String {
    if mic_err == sys_err {
        return mic_err.to_string();
    }
    format!("обе дорожки не удались — мик: {mic_err}; система: {sys_err}")
}

/// Одна дорожка целиком: сообщить об отправке, отправить, запомнить id для
/// отмены, сообщить об ожидании, дождаться.
///
/// Обе стадии эмитятся ЗДЕСЬ, за дорожку, а не разом в `run_transcription` до
/// начала всей работы. Раньше `uploading` ставился ДО построения клиента и ДО
/// `submit()` у первой дорожки, а `polling` — сразу следом, тоже до реальной
/// отправки: разница между ними жила на экране доли секунды (время собрать
/// `reqwest::Client`), а всё время настоящей заливки — до 115 МБ дорожки —
/// шло уже под меткой «Расшифровываю…», и «Отправляю…» не было видно вовсе.
/// Здесь `uploading` стоит перед `submit()`, `polling` — после `note_job()`,
/// и оба раза за дорожку (mic, потом system), а не один раз за всю запись.
///
/// id кладётся в очередь ДО ожидания — иначе отмена, нажатая в первую же
/// минуту, не нашла бы что гасить на шлюзе.
async fn дорожка_целиком(
    mode: transcribe::Mode,
    client: &reqwest::Client,
    url: &str,
    key: &str,
    path: &Path,
    label: transcribe::Label,
    queue: &TranscribeQueue,
    app: &AppHandle,
    folder: &Option<String>,
    base: &str,
) -> Result<transcribe::TrackResult, transcribe::TranscribeError> {
    match mode {
        // «Отправляю…» здесь было бы враньём: локальный движок никуда не
        // шлёт, а whisper-server на localhost принимает файл за секунду и
        // дальше считает — суть происходящего «Расшифровываю…».
        transcribe::Mode::Local | transcribe::Mode::WhisperCpp => {
            emit_transcribe_progress(app, folder, base, "polling")
        }
        transcribe::Mode::Gateway => emit_transcribe_progress(app, folder, base, "uploading"),
    }
    transcribe::transcribe_track(mode, client, url, key, path, label, |job_id| {
        queue.note_job(job_id);
        emit_transcribe_progress(app, folder, base, "polling");
    })
    .await
}

/// Дорожка, часть которой уже расшифрована кусками по ходу записи: шлюзу
/// уходит только хвост от `cut`, его реплики встают на своё время. Без
/// готовых кусков (`done` пуст) — дорожка целиком, как всегда.
///
/// Хвост не удался — дорожка целиком: куски без хвоста дали бы расшифровку
/// без конца встречи, а «не транскрибирована» на всю дорожку из-за последних
/// минут было бы хуже, чем лишние минуты ожидания.
#[allow(clippy::too_many_arguments)]
async fn дорожка_с_кусками(
    mode: transcribe::Mode,
    client: &reqwest::Client,
    url: &str,
    key: &str,
    path: &Path,
    label: transcribe::Label,
    done: Option<transcribe::TrackResult>,
    cut: u64,
    n: usize,
    queue: &TranscribeQueue,
    app: &AppHandle,
    folder: &Option<String>,
    base: &str,
) -> Result<transcribe::TrackResult, transcribe::TranscribeError> {
    if let Some(mut done) = done {
        let track = path.file_name().and_then(|f| f.to_str()).unwrap_or("track.wav");
        match live::cut_to_file(path, cut, u64::MAX, &format!("tail.{track}")) {
            Ok(None) => return Ok(done),
            Ok(Some(tail_path)) => {
                let tail = дорожка_целиком(mode, client, url, key, &tail_path, label, queue, app, folder, base).await;
                let _ = std::fs::remove_file(&tail_path);
                match tail {
                    Ok(t) if live::usable(&t) => {
                        let offset = cut as f64 / meeting_recorder::storage::SAMPLE_RATE as f64;
                        live::append(&mut done, live::shift(t, offset, n));
                        return Ok(done);
                    }
                    Ok(_) => log::warn!("{base}: хвост {track} без времени, расшифровываю дорожку целиком"),
                    Err(e) => log::warn!("{base}: хвост {track} не расшифровался ({e}), расшифровываю целиком"),
                }
            }
            Err(e) => log::warn!("{base}: хвост {track} не вырезался ({e}), расшифровываю целиком"),
        }
    }
    дорожка_целиком(mode, client, url, key, path, label, queue, app, folder, base).await
}

fn main() {
    // Chrome запустил нас хостом расширения для Google Meet (`meet_names.rs`):
    // принять события и выйти. Раньше всего остального — без окна, трея,
    // захвата звука и второго экземпляра в Dock.
    let args: Vec<String> = std::env::args().collect();
    if meet_names::is_host_invocation(&args) {
        meet_names::run_host();
        return;
    }

    let (tx, rx) = channel::<Ctl>();
    let tray_tx = tx.clone();
    // Один счётчик на весь процесс: команда и аудио-поток обязаны видеть одно
    // и то же число, иначе эпоха ничего не различает. См. докблок
    // `audio::MonitorEpoch`.
    let monitor_epoch: audio::MonitorEpoch = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let monitor_epoch_audio = monitor_epoch.clone();
    let hotkey_tx = tx.clone();
    let (transcribe_queue, transcribe_rx) = TranscribeQueue::new();

    tauri::Builder::default()
        // Первым — до .manage(Status::default()), у которого свой докблок
        // «аудио-поток пишет сюда с первой же строки»: если сбой случится
        // раньше, чем плагин поднимется, он снова уйдёт в никуда, ровно как
        // раньше уходил eprintln! из GUI без консоли.
        .plugin(
            tauri_plugin_log::Builder::new()
                .targets([
                    Target::new(TargetKind::LogDir { file_name: None }),
                    Target::new(TargetKind::Stdout),
                ])
                .level(log::LevelFilter::Info)
                .build(),
        )
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .manage(Cmd(Mutex::new(tx)))
        .manage(MonitorEpochState(monitor_epoch))
        // Заводится до setup(): аудио-поток пишет сюда с первой же строки, а
        // фатальная ошибка там случается раньше, чем webview успеет подписаться.
        .manage(Status::default())
        .manage(Cache::default())
        .manage(update::UpdateState::default())
        .manage(transcribe_queue)
        .manage(live::LiveParts::default())
        .invoke_handler(tauri::generate_handler![
            send_event,
            get_state,
            list_recordings,
            open_folder,
            open_privacy_settings,
            open_repository,
            open_url,
            list_mic_devices,
            get_config,
            set_mic_device,
            set_language,
            set_theme,
            set_transcribe_config,
            set_transcribe_mode,
            get_screen_support,
            set_screen_mode,
            request_screen_permission,
            open_screen_privacy,
            list_screen_apps,
            list_screen_sources,
            set_screen_source,
            set_screen_hide_self,
            set_live_meet,
            get_screen_settings,
            get_screen_status,
            set_transcribe_server,
            local_model_status,
            local_model_download,
            local_model_remove,
            set_monitor,
            set_mic_muted,
            decline_unmute_question,
            rename_recording,
            delete_recording,
            set_audio_retention,
            transcribe_recording,
            cancel_transcription,
            open_recording_folder,
            transcript_path,
            read_transcript,
            animate_window_width,
            calendar::commands::calendar_status,
            calendar::commands::calendar_connect,
            calendar::commands::calendar_cancel_connect,
            calendar::commands::calendar_disconnect,
            calendar::commands::calendar_join,
            calendar::commands::calendar_dismiss,
            audio::ask_menu,
            update_status,
            update_skip,
            update_check,
            update_in_app,
            update_install
        ])
        .setup(move |app| {
            // Окно стартует без панели расшифровки — значит, только список:
            // по ширине его не растянуть (см. `пределы_ширины_macos`).
            if let Some(w) = app.get_webview_window("main") {
                #[cfg(target_os = "macos")]
                {
                    let для_потока = w.clone();
                    let _ = w.run_on_main_thread(move || пределы_ширины_macos(&для_потока, false));
                }
                #[cfg(not(target_os = "macos"))]
                let _ = пределы_ширины(&w, false);
            }
            // Приложение живёт в Dock как обычное (`ActivationPolicy::Regular`),
            // а не только в строке меню. Раньше здесь стояла `Accessory`: окно
            // стартовало скрытым, крестик его прятал, и иконка в Dock без
            // видимого окна и без обработчика повторного открытия только вводила
            // бы в заблуждение. Обе причины отпали: окно стартует видимым
            // (`"visible": true` в `tauri.conf.json`), а клик по иконке теперь
            // обрабатывает `RunEvent::Reopen` в `main()` — показывает и
            // фокусирует главное окно, если видимых окон нет.
            //
            // Парная половина этого решения раньше была в `LSUIElement`
            // (`src-tauri/Info.plist`) — ключ снят вместе со сменой политики,
            // Dock теперь должен быть виден с самого запуска.
            //
            // На показ окна из `status::fatal` это не влияет: `set_focus()` в
            // tao — это `makeKeyAndOrderFront` + `activateIgnoringOtherApps`, то
            // есть явная активация, которая работает одинаково у обеих политик.
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Regular);

            // Прописать MeetRec хостом расширения для Google Meet. Каждый
            // запуск: приложение могли перенести или обновить, а путь в
            // манифесте браузера должен вести на текущее. Файлы — не повод
            // задерживать окно, поэтому отдельным потоком.
            #[cfg(target_os = "macos")]
            std::thread::spawn(|| match meet_names::register_host() {
                Ok(browsers) => log::info!("Google Meet: хост расширения прописан для {browsers:?}"),
                Err(e) => log::warn!("Google Meet: хост расширения не прописан: {e}"),
            });

            let handle = app.handle().clone();

            // Действующий язык нужен ДО tray::build(): трей рисует свои
            // тексты один раз при сборке меню, и решать на каком языке позже
            // уже нечем — второй сборки меню не будет, только точечные правки
            // текста (см. set_language).
            let lang = i18n::effective_lang(Config::load(&handle).language.as_deref());
            app.manage(i18n::ActiveLang::new(lang));

            tray::build(&handle, tray_tx)?;

            // Календарь — после трея (его пункты встают в готовое меню) и до
            // аудио-потока (тот спрашивает календарь при каждом взводе).
            calendar::init(&handle);

            // Ctrl+Shift+R — toggle. Что именно делать, решает аудио-поток по
            // состоянию машины: хоткей обязан работать и с закрытым окном, а
            // спрашивать состояние у webview, которого может не быть на экране,
            // — способ однажды не остановить запись.
            let shortcut = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyR);
            app.global_shortcut().on_shortcut(shortcut, move |app, _sc, event| {
                // Только на нажатие: без этого один хоткей даёт две команды
                // (нажатие + отпускание), то есть старт и мгновенный стоп.
                if event.state() != ShortcutState::Pressed {
                    return;
                }
                // Хоткей — самый молчаливый из входов: нажатие вслепую, без
                // окна и без меню. Проглотить здесь ошибку значит оставить
                // пользователя уверенным, что запись идёт.
                if hotkey_tx.send(Ctl::Toggle).is_err() {
                    status::fatal(app, status::DEAD.to_string());
                }
            })?;

            // Аудио-поток. Всё !Send рождается ВНУТРИ него.
            let mic = Config::load(&handle).choice();
            std::thread::spawn(move || {
                audio::run(handle, rx, recordings_root(), mic, monitor_epoch_audio)
            });

            spawn_transcribe_worker(app.handle().clone(), transcribe_rx);
            live::spawn_worker(app.handle().clone());
            spawn_retention_worker(app.handle().clone());
            spawn_update_worker(app.handle().clone());
            Ok(())
        })
        .on_window_event(|window, event| {
            // Крестик прячет окно, а не выходит: это трей-приложение, детект
            // обязан продолжать работать. Выход — только через меню трея, где он
            // проходит через финализацию записи.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .build(tauri::generate_context!())
        .expect("не удалось запустить приложение")
        .run(|app_handle, event| {
            // Только что поставили обновление — процесс уходит, новая версия
            // запускается (см. `update::relaunch`).
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Exit = event {
                update::relaunch(app_handle);
            }

            // Клик по иконке в Dock у приложения без видимых окон присылает
            // `Reopen` — без этого обработчика повторится ровно та проблема,
            // из-за которой Dock когда-то убирали (см. докблок в `setup()`):
            // иконка есть, а клик по ней ничего не делает.
            //
            // Вариант существует только на macOS (`tauri` 2.11.5, `app.rs`,
            // `enum RunEvent::Reopen`), поэтому и обработка — только под
            // `cfg(target_os = "macos")`, а не веткой `match`.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { has_visible_windows, .. } = event {
                if !has_visible_windows {
                    if let Some(w) = app_handle.get_webview_window("main") {
                        let _ = w.show();
                        let _ = w.set_focus();
                    }
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Каталог записей обязан выводиться из домашнего каталога ТЕКУЩЕГО
    /// пользователя, а не быть прибитым к чьему-то конкретному профилю.
    /// Раньше под Windows здесь стоял литерал `C:\Users\<username>\Recordings`,
    /// и на чужой машине приложение писало в чужой домашний каталог.
    #[cfg(target_os = "windows")]
    #[test]
    fn каталог_записей_выводится_из_профиля_пользователя() {
        let profile = std::env::var("USERPROFILE").expect("%USERPROFILE%");
        assert_eq!(recordings_root(), PathBuf::from(profile).join("Recordings"));
    }

    /// Симметричный сторож для macOS: ветки двух систем должны оставаться
    /// одинаковыми по смыслу, и если кто-то починит одну, вторая не должна
    /// тихо разъехаться.
    #[cfg(target_os = "macos")]
    #[test]
    fn каталог_записей_выводится_из_домашнего_каталога() {
        let home = std::env::var("HOME").expect("$HOME");
        assert_eq!(recordings_root(), PathBuf::from(home).join("Recordings"));
    }

    /// Запись без расшифровки и нулевой длительности: размеры в этих тестах
    /// исчисляются десятками байт, то есть меньше секунды звука.
    fn rec(name: &str, folder: Option<&str>, mic: bool, system: bool, size: u64) -> Recording {
        Recording {
            name: name.to_string(),
            folder: folder.map(str::to_string),
            mic,
            system,
            size,
            transcript: false,
            transcript_partial: false,
            duration_sec: 0,
            quiet_mic: false,
            recording_now: false,
            mic_muted: false,
        }
    }

    fn group(files: &[(Option<&str>, &str, u64)]) -> Vec<Recording> {
        group_with(files, &[])
    }

    /// То же, что `group`, но с найденными рядом папками `<основа>.transcript`
    /// — ключом `(основа, папка)`, каким их отдаёт `collect_files`.
    fn group_with(
        files: &[(Option<&str>, &str, u64)],
        transcripts: &[(&str, Option<&str>)],
    ) -> Vec<Recording> {
        group_full(files, transcripts, &[])
    }

    /// Полная форма стенда: файлы, расшифровки и длительности из
    /// файлов-спутников — тем же ключом `(основа, папка)`, каким их
    /// собирает `collect_files` в `found.durations`.
    fn group_full(
        files: &[(Option<&str>, &str, u64)],
        transcripts: &[(&str, Option<&str>)],
        durations: &[((&str, Option<&str>), u32)],
    ) -> Vec<Recording> {
        let transcripts: HashSet<(String, Option<String>)> = transcripts
            .iter()
            .map(|(b, f)| (b.to_string(), f.map(str::to_string)))
            .collect();
        let durations: HashMap<(String, Option<String>), u32> = durations
            .iter()
            .map(|((b, f), d)| ((b.to_string(), f.map(str::to_string)), *d))
            .collect();
        group_recordings(
            files
                .iter()
                .map(|(f, n, s)| (f.map(str::to_string), n.to_string(), *s)),
            &transcripts,
            &durations,
        )
    }

    /// Дорожка длиной ровно `sec` секунд: заголовок плюс отсчёты.
    fn wav_bytes(sec: u64) -> u64 {
        WAV_HEADER_BYTES + sec * WAV_BYTES_PER_SEC
    }

    #[test]
    fn пара_дорожек_склеивается_в_одну_запись() {
        assert_eq!(
            group(&[
                (None, "2026-07-17_14-45_zoom.mic.wav", 100),
                (None, "2026-07-17_14-45_zoom.system.wav", 20),
            ]),
            vec![rec("2026-07-17_14-45_zoom", None, true, true, 120)],
            "размер записи — сумма дорожек, имя — общая основа"
        );
    }

    /// Отсутствие дорожки — не косметика: пара mic+system и есть запись, и UI
    /// показывает неполную пару предупреждением.
    #[test]
    fn одинокая_дорожка_видна_как_неполная() {
        assert_eq!(
            group(&[(None, "2026-07-17_14-45_zoom.mic.wav", 100)]),
            vec![rec("2026-07-17_14-45_zoom", None, true, false, 100)]
        );
        assert_eq!(
            group(&[(None, "2026-07-17_14-45_zoom.system.wav", 100)]),
            vec![rec("2026-07-17_14-45_zoom", None, false, true, 100)]
        );
    }

    #[test]
    fn чужие_файлы_в_каталоге_не_наше_дело() {
        assert_eq!(
            group(&[
                (None, "заметки.txt", 10),
                (None, "2026-07-17_14-45_zoom.wav", 10),
                (None, "mic.wav", 10),
                (None, ".mic.wav.bak", 10),
                (None, "2026-07-17_14-45_zoom.mic.wav", 100),
            ]),
            vec![rec("2026-07-17_14-45_zoom", None, true, false, 100)]
        );
    }

    /// Основа начинается с `YYYY-MM-DD_HH-MM`, поэтому лексикографический
    /// порядок BTreeMap и есть хронологический, а `.rev()` даёт «свежее сверху».
    #[test]
    fn свежее_сверху_независимо_от_порядка_обхода() {
        let list = group(&[
            (None, "2026-07-17_09-00_meet.mic.wav", 1),
            (None, "2026-07-18_10-00_zoom.mic.wav", 1),
            (None, "2026-07-16_23-59_teams.mic.wav", 1),
        ]);
        let names: Vec<&str> = list.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "2026-07-18_10-00_zoom",
                "2026-07-17_09-00_meet",
                "2026-07-16_23-59_teams"
            ]
        );
    }

    /// `_N` у повтора в ту же минуту — часть основы (см. `app::with_seq`),
    /// значит это отдельная запись, а не вторая дорожка первой.
    #[test]
    fn повтор_в_ту_же_минуту_это_отдельная_запись() {
        let list = group(&[
            (None, "2026-07-17_14-45_zoom.mic.wav", 1),
            (None, "2026-07-17_14-45_zoom.system.wav", 1),
            (None, "2026-07-17_14-45_zoom_2.mic.wav", 5),
            (None, "2026-07-17_14-45_zoom_2.system.wav", 5),
        ]);
        assert_eq!(
            list,
            vec![
                rec("2026-07-17_14-45_zoom_2", None, true, true, 10),
                rec("2026-07-17_14-45_zoom", None, true, true, 2),
            ]
        );
    }

    #[test]
    fn пустой_каталог_это_пустой_список_а_не_ошибка() {
        assert_eq!(group(&[]), vec![]);
    }

    #[test]
    fn записи_из_подпапки_и_из_корня_живут_в_одном_списке() {
        let list = group(&[
            (Some("2026-07"), "2026-07-30_13-03_chrome.mic.wav", 10),
            (Some("2026-07"), "2026-07-30_13-03_chrome.system.wav", 10),
            (None, "2026-06-01_10-00_zoom.mic.wav", 5),
        ]);
        assert_eq!(
            list,
            vec![
                rec("2026-07-30_13-03_chrome", Some("2026-07"), true, true, 20),
                rec("2026-06-01_10-00_zoom", None, true, false, 5),
            ],
            "порядок хронологический независимо от папки"
        );
    }

    #[test]
    fn папка_записи_запоминается() {
        let list = group(&[(Some("2026-07"), "2026-07-30_13-03_chrome.mic.wav", 1)]);
        assert_eq!(list[0].folder.as_deref(), Some("2026-07"));
    }

    /// БЛОКЕР ревью: одна и та же основа в двух разных папках — сценарий
    /// прерванной миграции (`.mic.wav` не успел переехать, `.system.wav` уже в
    /// `2026-07/`) или коллизии имён между корнем и месячной папкой
    /// (`free_name_pair` не видит файлы корня). Раньше ключом группировки была
    /// только основа, и обе половинки схлопывались в одну «полную» запись, чья
    /// `folder` бралась от первого встреченного файла, — «Переименовать»
    /// переименовало бы только эту половину, вторая дорожка молча осталась бы
    /// под старым именем. Ключ `(base, folder)` обязан показать это честно:
    /// ДВЕ неполные записи, каждая под своей папкой, а не одна целая.
    #[test]
    fn одна_основа_в_двух_папках_даёт_две_неполные_записи_а_не_одну_целую() {
        let list = group(&[
            (Some("2026-07"), "2026-07-30_13-03_chrome.mic.wav", 10),
            (None, "2026-07-30_13-03_chrome.system.wav", 20),
        ]);
        assert_eq!(
            list,
            vec![
                rec("2026-07-30_13-03_chrome", Some("2026-07"), true, false, 10),
                rec("2026-07-30_13-03_chrome", None, false, true, 20),
            ],
            "половинки одной основы из разных папок не имеют права слиться в одну запись"
        );
    }

    #[test]
    fn месячной_папкой_считается_только_yyyy_mm() {
        assert!(is_month_folder("2026-07"));
        assert!(!is_month_folder("2026-7"));
        assert!(!is_month_folder("2026-07-30"));
        assert!(!is_month_folder("архив"));
        assert!(!is_month_folder(""));
    }

    // ---- расшифровка ---------------------------------------------------------

    /// Гвоздь задачи: раньше обход каталога пропускал всё, что не файл, а
    /// расшифровка лежит именно папкой — окно предлагало расшифровать заново
    /// уже расшифрованную запись, и так каждый раз.
    #[test]
    fn папка_расшифровки_рядом_помечает_запись() {
        let files = [
            (None, "2026-07-17_14-45_zoom.mic.wav", 100),
            (None, "2026-07-17_14-45_zoom.system.wav", 20),
        ];
        assert!(
            !group_with(&files, &[])[0].transcript,
            "без папки рядом расшифровки нет"
        );
        assert!(
            group_with(&files, &[("2026-07-17_14-45_zoom", None)])[0].transcript,
            "папка 2026-07-17_14-45_zoom.transcript рядом с дорожками и есть признак расшифровки"
        );
    }

    /// Ключ пометки — тот же `(основа, папка)`, что и у группировки. Одна
    /// основа может лежать в двух папках сразу (см.
    /// `одна_основа_в_двух_папках_даёт_две_неполные_записи_а_не_одну_целую`), и
    /// расшифровка корневой половины не имеет отношения к половине в `2026-07`.
    #[test]
    fn расшифровка_из_другой_папки_не_приписывается_записи() {
        let list = group_with(
            &[
                (Some("2026-07"), "2026-07-30_13-03_chrome.mic.wav", 10),
                (None, "2026-07-30_13-03_chrome.system.wav", 20),
            ],
            &[("2026-07-30_13-03_chrome", None)],
        );
        assert_eq!(
            list.iter().map(|r| r.transcript).collect::<Vec<_>>(),
            vec![false, true],
            "помечена обязана быть корневая запись, а не тёзка из месячной папки"
        );
    }

    /// Папка расшифровки без единой дорожки рядом — это ровно то состояние,
    /// в которое запись приводит автоочистка старого аудио (см.
    /// `retention.rs`): звук в корзине, расшифровка на месте. Список обязан
    /// показать такую запись, а не проглотить её молча, — иначе от встречи
    /// не осталось бы и следа в интерфейсе, хотя расшифровка жива на диске.
    #[test]
    fn одинокая_папка_расшифровки_это_запись_с_вычищенным_звуком() {
        let list = group_with(&[], &[("2026-07-17_14-45_zoom", None)]);
        let mut ожидание = rec("2026-07-17_14-45_zoom", None, false, false, 0);
        ожидание.transcript = true;
        assert_eq!(list, vec![ожидание]);
    }

    /// Единственный тест здесь, которому нужен настоящий диск: остальное про
    /// расшифровку — чистая логика, а вот «обход видит папку, а не только
    /// файлы» проверяется только обходом. Раньше `collect_files` отбрасывал всё,
    /// что не файл, и никакая правка группировки этого бы не исправила.
    #[test]
    fn обход_каталога_находит_папки_расшифровок_и_в_корне_и_в_месяце() {
        let root = std::env::temp_dir().join(format!("mr-collect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("2026-06-01_10-00_zoom.transcript")).unwrap();
        std::fs::create_dir_all(root.join("2026-07/2026-07-30_13-03_chrome.transcript")).unwrap();
        std::fs::create_dir_all(root.join("архив")).unwrap();
        std::fs::write(root.join("2026-06-01_10-00_zoom.mic.wav"), b"x").unwrap();

        let found = collect_files(&root).unwrap();
        let mut got: Vec<_> = found.transcripts.iter().cloned().collect();
        got.sort();
        assert_eq!(
            got,
            vec![
                ("2026-06-01_10-00_zoom".to_string(), None),
                (
                    "2026-07-30_13-03_chrome".to_string(),
                    Some("2026-07".to_string())
                ),
            ],
            "папка месяца и посторонний каталог расшифровками не считаются"
        );
        assert_eq!(
            found.files,
            vec![(None, "2026-06-01_10-00_zoom.mic.wav".to_string(), 1)],
            "дорожки собираются как и раньше, внутрь .transcript обход не заходит"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- длительность --------------------------------------------------------

    /// Караул при правке формата записи: `duration_sec` считается по размеру
    /// файла, и смена частоты дискретизации или разрядности тихо сделает из неё
    /// вранье в разы.
    #[test]
    fn секунда_дорожки_весит_32000_байт() {
        assert_eq!(
            WAV_BYTES_PER_SEC, 32_000,
            "\n\
             Формат дорожки изменился: моно 16 бит при 16000 Гц — это 32000 байт\n\
             в секунду (src/storage.rs, WavSink::create).\n\
             \n\
             Длительность записи считается по размеру файла, а не по заголовку,\n\
             поэтому новый формат обязан приехать сюда вместе с правкой ядра —\n\
             иначе окно покажет «40 мин» там, где записано 20.\n"
        );
    }

    /// Гвоздь задачи: `size` — сумма дорожек, и делить её пополам нельзя.
    /// Ровно тот случай, который окно и так помечает предупреждением: system
    /// оборвалась на 25-й минуте, mic писался все 40. Оценка по сумме дала бы
    /// 32 минуты — не длительность ни одной из дорожек.
    #[test]
    fn длительность_считается_по_более_полной_дорожке_а_не_по_сумме() {
        let list = group(&[
            (None, "2026-07-17_14-45_zoom.mic.wav", wav_bytes(2400)),
            (None, "2026-07-17_14-45_zoom.system.wav", wav_bytes(1500)),
        ]);
        assert_eq!(list[0].duration_sec, 2400, "40 минут, а не 32 и не 65");
        assert_eq!(
            list[0].size,
            wav_bytes(2400) + wav_bytes(1500),
            "size остаётся суммой — на нём держится показ занятого места"
        );
    }

    #[test]
    fn порядок_обхода_дорожек_на_длительность_не_влияет() {
        let list = group(&[
            (None, "2026-07-17_14-45_zoom.system.wav", wav_bytes(1500)),
            (None, "2026-07-17_14-45_zoom.mic.wav", wav_bytes(2400)),
        ]);
        assert_eq!(list[0].duration_sec, 2400);
    }

    #[test]
    fn у_одинокой_дорожки_длительность_её_собственная() {
        let list = group(&[(None, "2026-07-17_14-45_zoom.mic.wav", wav_bytes(600))]);
        assert_eq!(list[0].duration_sec, 600);
    }

    /// Показать «10 мин» у записи 9:59 — соврать в большую сторону. Обрезаем вниз.
    #[test]
    fn неполная_секунда_обрезается_вниз() {
        assert_eq!(duration_sec(wav_bytes(599) + WAV_BYTES_PER_SEC - 1), 599);
    }

    /// Файл, у которого есть заголовок и нет данных, остаётся после падения
    /// посреди записи. Нулевая длительность честнее единицы.
    #[test]
    fn файл_без_звука_или_короче_заголовка_даёт_ноль() {
        assert_eq!(duration_sec(wav_bytes(0)), 0, "один заголовок — ноль секунд");
        assert_eq!(duration_sec(10), 0, "обрезанный файл не уходит в минус");
        assert_eq!(duration_sec(0), 0);
    }

    // ---- meta.json: длительность переживает автоочистку -----------------

    /// Гвоздь задачи: файл-спутник знает точную длительность и обязан
    /// побеждать оценку по размеру `.wav`, даже когда сам `.wav` цел и
    /// расчёт по нему тоже возможен.
    #[test]
    fn meta_json_побеждает_расчёт_по_размеру_даже_когда_wav_на_месте() {
        let list = group_full(
            &[(None, "2026-07-17_14-45_zoom.mic.wav", wav_bytes(2400))],
            &[],
            &[(("2026-07-17_14-45_zoom", None), 3120)],
        );
        assert_eq!(
            list[0].duration_sec, 3120,
            "meta.json важнее расчёта по размеру, а не наоборот"
        );
    }

    /// Ровно тот сценарий, ради которого задача и делалась: автоочистка
    /// забрала `.wav`, расшифровка (и с ней файл-спутник) осталась —
    /// длительность обязана остаться видимой, а не превратиться в ноль.
    #[test]
    fn meta_json_переживший_чистку_даёт_длительность_без_wav() {
        let list = group_full(
            &[],
            &[("2026-07-17_14-45_zoom", None)],
            &[(("2026-07-17_14-45_zoom", None), 3120)],
        );
        assert_eq!(list.len(), 1);
        assert!(!list[0].mic && !list[0].system, "дорожек уже нет");
        assert_eq!(
            list[0].duration_sec, 3120,
            "длительность из meta.json обязана пережить чистку .wav"
        );
    }

    /// Без файла-спутника ничего не меняется — старые записи, для которых он
    /// никогда не создавался, по-прежнему считаются по размеру.
    #[test]
    fn без_meta_json_расчёт_остаётся_по_размеру_как_раньше() {
        let list = group(&[(None, "2026-07-17_14-45_zoom.mic.wav", wav_bytes(600))]);
        assert_eq!(list[0].duration_sec, 600);
    }

    /// `read_meta` не роняет обход каталога: битый или пустой
    /// файл-спутник просто не даёт ключа, а не паникует и не топит остальные
    /// записи в `collect_files`.
    #[test]
    fn битый_meta_json_не_читается_и_не_роняет_список() {
        let dir = std::env::temp_dir().join(format!(
            "mr-meta-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("создать временный каталог");

        std::fs::write(dir.join("битый.meta.json"), b"{ not json").unwrap();
        assert_eq!(read_meta(&dir.join("битый.meta.json")).map(|m| m.duration_sec), None);

        std::fs::write(dir.join("пустой.meta.json"), b"").unwrap();
        assert_eq!(read_meta(&dir.join("пустой.meta.json")).map(|m| m.duration_sec), None);

        assert_eq!(read_meta(&dir.join("нет-такого.meta.json")).map(|m| m.duration_sec), None);

        std::fs::write(dir.join("живой.meta.json"), br#"{"v":1,"duration_sec":42}"#).unwrap();
        assert_eq!(read_meta(&dir.join("живой.meta.json")).map(|m| m.duration_sec), Some(42));

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn qi(base: &str) -> QueueItem {
        QueueItem { folder: None, base: base.to_string() }
    }

    #[test]
    fn первая_запись_в_очереди_получает_позицию_1() {
        let (q, mut rx) = TranscribeQueue::new();
        assert_eq!(q.enqueue(qi("a")), Ok(1));
        assert_eq!(rx.try_recv(), Ok(qi("a")), "воркер обязан получить её немедленно");
    }

    /// Гвоздь задачи: вторая запись не отвергается ошибкой, как было раньше
    /// («уже идёт транскрипция другой записи»), а встаёт следующей.
    #[test]
    fn вторая_запись_пока_первая_обрабатывается_встаёт_второй_а_не_отвергается() {
        let (q, mut rx) = TranscribeQueue::new();
        assert_eq!(q.enqueue(qi("a")), Ok(1));
        assert_eq!(q.enqueue(qi("b")), Ok(2));
        assert_eq!(rx.try_recv(), Ok(qi("a")));
        assert_eq!(rx.try_recv(), Ok(qi("b")), "обе записи обязаны дойти до воркера по порядку");
    }

    /// Двойной клик по кнопке — реальный сценарий, а не гипотетический: между
    /// кликом и первым событием `transcribe-progress` кнопка ещё активна.
    /// Без дедупликации в очередь ушли бы два одинаковых задания.
    #[test]
    fn повторный_enqueue_той_же_записи_не_дублирует_и_отдаёт_ту_же_позицию() {
        let (q, mut rx) = TranscribeQueue::new();
        assert_eq!(q.enqueue(qi("a")), Ok(1));
        assert_eq!(q.enqueue(qi("b")), Ok(2));
        assert_eq!(
            q.enqueue(qi("a")),
            Ok(1),
            "повторная постановка уже стоящей в очереди записи не создаёт вторую копию"
        );
        assert_eq!(rx.try_recv(), Ok(qi("a")));
        assert_eq!(rx.try_recv(), Ok(qi("b")));
        assert!(
            rx.try_recv().is_err(),
            "третьего сообщения в канале быть не должно — дубликат не отправлялся"
        );
    }

    #[test]
    fn finish_front_убирает_обработанную_запись_и_отдаёт_остальных_по_порядку() {
        let (q, _rx) = TranscribeQueue::new();
        q.enqueue(qi("a")).unwrap();
        q.enqueue(qi("b")).unwrap();
        q.enqueue(qi("c")).unwrap();
        assert_eq!(q.finish_front(), vec![qi("b"), qi("c")]);
    }

    #[test]
    fn finish_front_на_последней_записи_отдаёт_пустую_очередь() {
        let (q, _rx) = TranscribeQueue::new();
        q.enqueue(qi("a")).unwrap();
        assert_eq!(q.finish_front(), Vec::<QueueItem>::new());
    }


    // ---- отмена расшифровки -------------------------------------------------

    /// Между тем, как открылось меню «⋯», и тем, как нажали «Отменить»,
    /// расшифровка успевает закончиться. Это обычный ход событий, а не сбой.
    #[test]
    fn отмена_записи_которой_в_очереди_нет_ничего_не_меняет() {
        let (q, _rx) = TranscribeQueue::new();
        q.enqueue(qi("a")).unwrap();
        assert_eq!(q.cancel(&qi("b")), Ok(Cancelled::Unknown));
        assert_eq!(q.finish_front(), Vec::<QueueItem>::new(), "очередь не тронута");
    }

    /// Позиции пересчитываются той же арифметикой, что и после `finish_front`:
    /// снялась вторая — третья становится второй.
    #[test]
    fn снятая_из_середины_запись_освобождает_позицию_следующим() {
        let (q, _rx) = TranscribeQueue::new();
        q.enqueue(qi("a")).unwrap();
        q.enqueue(qi("b")).unwrap();
        q.enqueue(qi("c")).unwrap();
        q.start_front(&qi("a")).expect("первая пошла в работу");

        assert_eq!(q.cancel(&qi("b")), Ok(Cancelled::Dropped(vec![(2, qi("c"))])));
        assert_eq!(q.finish_front(), vec![qi("c")]);
    }

    /// Идущей записи новая позиция не сообщается: у неё на экране стадия
    /// («отправка», «расшифровка»), и `queued:1` поверх стадии читался бы как
    /// откат назад.
    #[test]
    fn идущей_записи_позиция_не_пересылается() {
        let (q, _rx) = TranscribeQueue::new();
        q.enqueue(qi("a")).unwrap();
        q.enqueue(qi("b")).unwrap();
        q.start_front(&qi("a")).expect("первая пошла в работу");

        assert_eq!(q.cancel(&qi("b")), Ok(Cancelled::Dropped(vec![])));
    }

    #[test]
    fn идущая_запись_не_вычёркивается_из_очереди_а_получает_сигнал_остановиться() {
        let (q, _rx) = TranscribeQueue::new();
        q.enqueue(qi("a")).unwrap();
        q.enqueue(qi("b")).unwrap();
        let mut отмена = q.start_front(&qi("a")).expect("первая пошла в работу");

        assert_eq!(q.cancel(&qi("a")), Ok(Cancelled::Stopped(vec![])));
        assert!(отмена.try_recv().is_ok(), "сигнал обязан дойти до расшифровки");
        assert_eq!(
            q.finish_front(),
            vec![qi("b")],
            "с фронта снимается именно отменённая запись, а не следующая"
        );
    }

    /// Послать в `oneshot` можно единожды, поэтому после первой отмены канал
    /// пуст. Без отдельного флага «уже в работе» второе нажатие приняло бы
    /// идущую запись за ещё не начатую, вычеркнуло бы её из очереди — и
    /// `finish_front` снял бы с фронта следующую, ни разу не начатую.
    #[test]
    fn повторная_отмена_идущей_записи_не_съедает_следующую() {
        let (q, _rx) = TranscribeQueue::new();
        q.enqueue(qi("a")).unwrap();
        q.enqueue(qi("b")).unwrap();
        q.start_front(&qi("a")).expect("первая пошла в работу");

        assert_eq!(q.cancel(&qi("a")), Ok(Cancelled::Stopped(vec![])));
        assert_eq!(q.cancel(&qi("a")), Ok(Cancelled::Stopped(vec![])), "повтор — не ошибка");
        assert_eq!(q.finish_front(), vec![qi("b")]);
    }

    /// Окно между `recv` воркера и началом работы: запись уже первая в
    /// очереди, но ещё не пошла. Отменить её здесь — значит просто вычеркнуть,
    /// а не слать сигнал в никуда.
    #[test]
    fn ещё_не_начатый_фронт_отменяется_вычёркиванием() {
        let (q, _rx) = TranscribeQueue::new();
        q.enqueue(qi("a")).unwrap();

        assert_eq!(q.cancel(&qi("a")), Ok(Cancelled::Dropped(vec![])));
        assert!(
            q.start_front(&qi("a")).is_none(),
            "воркер не имеет права начать отменённую запись"
        );
    }

    /// Забрать запись из середины `tokio::mpsc` нельзя, поэтому в канале после
    /// отмены остаётся мёртвая копия. Ловит её `start_front`, сверяясь с
    /// фронтом очереди.
    #[test]
    fn мёртвая_копия_из_канала_воркеру_работать_не_даёт() {
        let (q, mut rx) = TranscribeQueue::new();
        q.enqueue(qi("a")).unwrap();
        q.enqueue(qi("b")).unwrap();
        q.start_front(&qi("a")).expect("первая пошла в работу");
        q.cancel(&qi("b")).unwrap();
        q.finish_front();

        assert_eq!(rx.try_recv(), Ok(qi("a")));
        assert_eq!(rx.try_recv(), Ok(qi("b")), "канал про отмену не знает");
        assert!(q.start_front(&qi("b")).is_none(), "но работать по ней нельзя");
    }

    /// Отменили не глядя, спохватились, поставили заново — запись обязана
    /// пойти в работу, несмотря на мёртвую копию, которая всё ещё лежит в
    /// канале впереди новой.
    #[test]
    fn снятую_запись_можно_поставить_заново() {
        let (q, mut rx) = TranscribeQueue::new();
        q.enqueue(qi("a")).unwrap();
        q.enqueue(qi("b")).unwrap();
        q.start_front(&qi("a")).expect("первая пошла в работу");
        q.cancel(&qi("b")).unwrap();

        assert_eq!(q.enqueue(qi("b")), Ok(2), "встала заново, за идущей");
        q.finish_front();
        assert_eq!(rx.try_recv(), Ok(qi("a")));
        assert_eq!(rx.try_recv(), Ok(qi("b")), "мёртвая копия");
        assert!(q.start_front(&qi("b")).is_some(), "живая постановка — можно работать");
        assert_eq!(rx.try_recv(), Ok(qi("b")), "а это уже сама постановка");
    }

    /// Чтобы отменить задачу на шлюзе, надо знать её id. Он появляется только
    /// после отправки, поэтому очередь обязана уметь его принять на ходу —
    /// и вернуть вместе с исходом `cancel()`, когда запись действительно
    /// идущая (см. `Cancelled::Stopped`).
    #[test]
    fn идущая_запись_запоминает_id_задач_шлюза() {
        let (queue, _rx) = TranscribeQueue::new();
        let item = qi("встреча");
        queue.enqueue(item.clone()).expect("постановка");
        queue.start_front(&item).expect("старт");

        queue.note_job("job_mic".to_string());
        queue.note_job("job_sys".to_string());

        assert_eq!(
            queue.cancel(&item),
            Ok(Cancelled::Stopped(vec!["job_mic".to_string(), "job_sys".to_string()])),
        );
    }

    /// `Cancelled::Stopped` несёт id именно ЗАБРАННЫМИ: второй вызов
    /// `cancel()` не имеет права отдать те же id снова, иначе повторная
    /// отмена (см. `повторная_отмена_идущей_записи_не_съедает_следующую`)
    /// била бы по чужой, уже следующей задаче.
    #[test]
    fn забранные_id_второй_раз_не_отдаются() {
        let (queue, _rx) = TranscribeQueue::new();
        let item = qi("встреча");
        queue.enqueue(item.clone()).expect("постановка");
        queue.start_front(&item).expect("старт");
        queue.note_job("job_mic".to_string());

        assert_eq!(queue.cancel(&item), Ok(Cancelled::Stopped(vec!["job_mic".to_string()])));
        assert_eq!(queue.cancel(&item), Ok(Cancelled::Stopped(vec![])), "id одноразовые");
    }

    /// Следующая запись начинает с чистого листа: id предыдущей к ней
    /// отношения не имеют. Проверяется не напрямую (отдельного геттера для
    /// `jobs` больше нет — только `cancel()` их когда-либо отдаёт), а через
    /// отмену уже второй записи: не появись в ней чужой id, `finish_front`
    /// свою работу сделала.
    #[test]
    fn финиш_фронта_забывает_id_задач() {
        let (queue, _rx) = TranscribeQueue::new();
        let первая = qi("первая");
        queue.enqueue(первая.clone()).expect("постановка");
        queue.start_front(&первая).expect("старт");
        queue.note_job("job_old".to_string());

        queue.finish_front();

        let вторая = qi("вторая");
        queue.enqueue(вторая.clone()).expect("постановка");
        queue.start_front(&вторая).expect("старт");

        assert_eq!(
            queue.cancel(&вторая),
            Ok(Cancelled::Stopped(vec![])),
            "id не переезжают на следующую запись"
        );
    }

    // ---- recording_busy: общий стоп-кран для удаления и автоочистки --------

    /// Свободная запись — не занята ничем: не идёт, не в очереди на
    /// расшифровку.
    #[test]
    fn recording_busy_свободная_запись_не_занята() {
        let status = Status::default();
        let (queue, _rx) = TranscribeQueue::new();
        assert!(!recording_busy(&status, &queue, None, "2026-07-17_14-30_zoom"));
    }

    /// Запись, которая пишется прямо сейчас, занята — и ровно она, а не
    /// любая другая: `folder`/`base` сверяются оба, не только состояние.
    #[test]
    fn recording_busy_занята_пока_идёт_запись() {
        let status = Status::default();
        status.set_current_recording(Some(("2026-07".to_string(), "2026-07-17_14-30_zoom".to_string())));
        let (queue, _rx) = TranscribeQueue::new();

        assert!(recording_busy(&status, &queue, Some("2026-07"), "2026-07-17_14-30_zoom"));
        assert!(
            !recording_busy(&status, &queue, Some("2026-07"), "другая-запись"),
            "идёт другая запись — эта свободна"
        );
    }

    /// Запись в очереди на расшифровку (ждёт или уже обрабатывается) занята
    /// так же, как идущая: `TranscribeQueue::contains` не различает эти два
    /// случая намеренно — см. её докблок.
    #[test]
    fn recording_busy_занята_пока_расшифровывается_или_ждёт_очереди() {
        let status = Status::default();
        let (queue, _rx) = TranscribeQueue::new();
        queue.enqueue(qi("2026-07-17_14-30_zoom")).expect("постановка");

        assert!(recording_busy(&status, &queue, None, "2026-07-17_14-30_zoom"));
        assert!(!recording_busy(&status, &queue, None, "другая-запись"));
    }

    /// Локальная отмена обязана сработать, даже если шлюз недоступен: человек
    /// нажал кнопку, и кнопка не имеет права зависнуть от чужой сети. Неудача
    /// уходит в лог, а не на экран.
    ///
    /// Id идут ВНУТРИ исхода `cancel()`, не отдельным вызовом следом за ним:
    /// `tx.send(())` внутри `cancel()` будит воркер немедленно, и тот успевает
    /// дойти до `finish_front()` (которая чистит `jobs`) раньше, чем снаружи
    /// возьмут лок ещё раз отдельным вызовом. Раздельный вызов — гонка,
    /// которая молча теряет id и оставляет задачу висеть на шлюзе.
    #[test]
    fn отмена_идущей_забирает_id_для_гашения_на_шлюзе() {
        let (queue, _rx) = TranscribeQueue::new();
        let item = qi("встреча");
        queue.enqueue(item.clone()).expect("постановка");
        queue.start_front(&item).expect("старт");
        queue.note_job("job_mic".to_string());

        assert_eq!(
            queue.cancel(&item),
            Ok(Cancelled::Stopped(vec!["job_mic".to_string()])),
            "id обязаны прийти вместе с исходом — иначе гасить на шлюзе будет нечего"
        );
    }

    // ---- путь к папке записи ------------------------------------------------

    fn путь(folder: Option<&str>, base: &str, transcript: bool) -> Result<PathBuf, String> {
        recording_dir(Path::new("/записи"), folder, base, transcript)
    }

    #[test]
    fn запись_из_корня_показывается_самим_корнем() {
        assert_eq!(путь(None, "2026-07-17_14-30_zoom", false), Ok(PathBuf::from("/записи")));
    }

    #[test]
    fn запись_из_месячной_папки_показывается_этой_папкой() {
        assert_eq!(
            путь(Some("2026-07"), "2026-07-17_14-30_zoom", false),
            Ok(PathBuf::from("/записи/2026-07"))
        );
    }

    #[test]
    fn расшифровка_лежит_подпапкой_рядом_с_дорожками() {
        assert_eq!(
            путь(Some("2026-07"), "2026-07-17_14-30_zoom", true),
            Ok(PathBuf::from("/записи/2026-07/2026-07-17_14-30_zoom.transcript"))
        );
    }

    #[test]
    fn расшифровка_записи_из_корня_лежит_в_корне() {
        assert_eq!(
            путь(None, "2026-07-17_14-30_zoom", true),
            Ok(PathBuf::from("/записи/2026-07-17_14-30_zoom.transcript"))
        );
    }

    /// Из окна приходит имя папки, а не путь. Всё, что не `YYYY-MM`, — не наша
    /// подпапка: `collect_files` в другие и не заходит.
    #[test]
    fn папкой_может_быть_только_месячная() {
        for чужое in ["..", ".", "/", "2026-7", "2026-07/..", "../2026-07", "чужое"] {
            assert!(
                путь(Some(чужое), "2026-07-17_14-30_zoom", false).is_err(),
                "«{чужое}» не месячная папка и открываться не должна"
            );
        }
    }

    /// Основу человек меняет сам — и «Переименовать», и руками в Finder, где
    /// правил нет вообще. Уйти по ней вверх из каталога записей нельзя.
    #[test]
    fn основа_имени_не_выводит_за_каталог_записей() {
        for чужое in ["..", ".", "", "../секреты", "a/../../b", "/etc/passwd", "запись/"] {
            assert!(
                путь(Some("2026-07"), чужое, true).is_err(),
                "«{чужое}» не имя записи и открываться не должно"
            );
        }
    }

    /// Проверка основы не зависит от того, в подпапку идём или нет: правило
    /// «всё, что пришло из окна, проверено» не должно держаться на ветке.
    #[test]
    fn чужая_основа_отвергается_и_без_расшифровки() {
        assert!(путь(Some("2026-07"), "../секреты", false).is_err());
    }

    /// Кириллица, точки и пробелы внутри имени — обычное дело после
    /// переименования; отвергать их незачем.
    #[test]
    fn обычное_переименованное_имя_проходит() {
        assert_eq!(
            путь(Some("2026-07"), "2026-07-17_14-30_созвон с артёмом v1.2", true),
            Ok(PathBuf::from(
                "/записи/2026-07/2026-07-17_14-30_созвон с артёмом v1.2.transcript"
            ))
        );
    }

    // ---- файл расшифровки внутри .transcript ---------------------------------

    /// Уникальный временный каталог — единственному тесту здесь, которому
    /// нужен настоящий диск, по тому же приёму, что и у
    /// `обход_каталога_находит_папки_расшифровок_и_в_корне_и_в_месяце` выше.
    fn scratch_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mr-transcript-md-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("создать временный каталог");
        path
    }

    /// После переименования папка `.transcript` едет вместе с записью
    /// (`rename.rs`), а файл внутри неё — нет: его имя застыло на моменте
    /// расшифровки. `find_transcript_md` обязан найти его по расширению, а не
    /// по составленному из новой основы имени.
    #[test]
    fn находит_md_с_именем_старой_основы() {
        let dir = scratch_dir("найден");
        std::fs::write(dir.join("2026-07-30_13-03_chrome.md"), "текст").unwrap();
        std::fs::write(dir.join("2026-07-30_13-03_chrome.txt"), "текст").unwrap();

        let found = find_transcript_md(&dir).expect("файл должен найтись");
        assert_eq!(found, dir.join("2026-07-30_13-03_chrome.md"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ошибка_если_md_в_папке_нет() {
        let dir = scratch_dir("нет-файла");
        std::fs::write(dir.join("2026-07-30_13-03_chrome.txt"), "текст").unwrap();

        let err = find_transcript_md(&dir).unwrap_err();
        assert!(err.contains("нет файла расшифровки"), "текст ошибки: {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ошибка_если_папки_transcript_нет_вовсе() {
        let dir = std::env::temp_dir().join("mr-transcript-md-отсутствует-навсегда");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(find_transcript_md(&dir).is_err());
    }

    // ---- частичная расшифровка ------------------------------------------------

    #[test]
    fn частичная_если_не_вышла_дорожка_владельца() {
        let dir = scratch_dir("частичная-владелец");
        std::fs::write(
            dir.join("запись.md"),
            "_Дорожка владельца не транскрибирована: таймаут_\n\nостальной текст",
        )
        .unwrap();

        assert!(transcript_is_partial(&dir));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn частичная_если_не_вышла_дорожка_собеседников() {
        let dir = scratch_dir("частичная-собеседники");
        std::fs::write(
            dir.join("запись.md"),
            "_Дорожка собеседников не транскрибирована: 503_\n\nостальной текст",
        )
        .unwrap();

        assert!(transcript_is_partial(&dir));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn не_частичная_если_обе_дорожки_вышли() {
        let dir = scratch_dir("полная");
        std::fs::write(dir.join("запись.md"), "**Владелец**: привет\n\n**Собеседники**: привет").unwrap();

        assert!(!transcript_is_partial(&dir));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn не_частичная_если_файла_нет() {
        let dir = std::env::temp_dir().join("mr-transcript-partial-отсутствует-навсегда");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!transcript_is_partial(&dir));
    }

    // ---- tauri.conf.json ----------------------------------------------------

    /// Караул при значении, которое выглядит опечаткой и ею не является.
    ///
    /// `bundle.macOS.minimumSystemVersion` стоит `11.0`, хотя приложению нужна
    /// macOS 14.2, — иначе отказ на старой системе не дойдёт до человека:
    /// запуск перехватит Finder и откажет своими словами. Рассуждение записано
    /// в нескольких местах (докблок `MIN_MACOS` в `src/capture/macos.rs`,
    /// design-документ, план, README, `scripts/check-tap-lazy-bind.sh`), и ни
    /// одно из них не лежит внутри `src-tauri/` — то есть там, куда смотрит
    /// человек, решивший «привести в соответствие». JSON комментариев не держит;
    /// этот тест — единственный комментарий, который правка не сможет не
    /// заметить.
    ///
    /// Файл берётся `include_str!`, а не чтением с диска: так тест не зависит
    /// ни от рабочего каталога, ни от платформы, а расхождение всплывает уже
    /// при компиляции, если файл вообще исчезнет. `cfg` на нём нет намеренно —
    /// ключ правят чаще всего как раз не с macOS.
    #[test]
    fn минимальная_версия_macos_в_бандле_осталась_11_0() {
        const CONF: &str = include_str!("../tauri.conf.json");
        let conf: serde_json::Value =
            serde_json::from_str(CONF).expect("src-tauri/tauri.conf.json — не валидный JSON");

        assert_eq!(
            conf["bundle"]["macOS"]["minimumSystemVersion"].as_str(),
            Some("11.0"),
            "\n\
             bundle.macOS.minimumSystemVersion обязан остаться \"11.0\".\n\
             \n\
             Расхождение с настоящим требованием (macOS 14.2) выглядит \
             недосмотром, но им не является.\n\
             \n\
             ЗАЧЕМ. Этот ключ — LSMinimumSystemVersion в Info.plist, то есть гейт \
             Finder'а.\n\
             При 11.0 приложение на старой системе запускается, доходит до main, \
             зовёт\n\
             unsupported_reason() и объясняет человеку, что нужна 14.2 и почему. \
             При 14.2\n\
             запуск перехватит сама macOS и откажет своими словами — пользователь \
             не узнает,\n\
             чего именно не хватает, а мы не узнаем, что он вообще пытался.\n\
             \n\
             ЧЕГО ЭТОТ КЛЮЧ БОЛЬШЕ НЕ ДЕЛАЕТ. До 2026-08-17 он же держал \
             живучесть процесса:\n\
             в Tauri 2 он задаёт и MACOSX_DEPLOYMENT_TARGET, а ld при 11.x \
             связывал символы\n\
             тапа лениво. Опора оказалась зависящей от версии линкера — на \
             ld-1053.12\n\
             связывание жадное уже при 11.0. Теперь живучесть держит слабая \
             линковка\n\
             (-Wl,-weak_framework,CoreAudio в обоих build.rs), и её стерегут \
             отдельные тесты:\n\
             корневой_крейт_линкует_coreaudio_слабо (src/lib.rs) и \
             gui_крейт_линкует_coreaudio_слабо.\n\
             \n\
             Замеры и рассуждение целиком — докблок MIN_MACOS в \
             src/capture/macos.rs.\n\
             Проверка на собранном бандле: npm run check-tap-lazy-bind\n"
        );
    }

    // ---- build.rs -----------------------------------------------------------

    /// То же, что `корневой_крейт_линкует_coreaudio_слабо` в ядре, но для этого
    /// крейта: `cargo:rustc-link-arg` между крейтами не наследуется, линк у
    /// GUI-бинаря свой, и флаг ему нужен свой.
    ///
    /// Два почти одинаковых теста вместо одного общего — потому что забыть флаг
    /// можно в каждом файле по отдельности, и падать должен тот тест, который
    /// назовёт нужный файл.
    #[test]
    fn gui_крейт_линкует_coreaudio_слабо() {
        const BUILD_RS: &str = include_str!("../build.rs");
        assert!(
            BUILD_RS.contains("-Wl,-weak_framework,CoreAudio"),
            "\n\
             В src-tauri/build.rs пропал флаг слабой линковки CoreAudio:\n\
             \x20   println!(\"cargo:rustc-link-arg=-Wl,-weak_framework,CoreAudio\");\n\
             \n\
             Без него на macOS старее 14.2 dyld убивает GUI с \"Symbol not found:\n\
             _AudioHardwareCreateProcessTap\" ДО main: ни окна, ни тоста, ни \
             объяснения.\n\
             \n\
             Докблок MIN_MACOS в src/capture/macos.rs, проверка на бандле:\n\
             \x20   npm run check-tap-lazy-bind\n"
        );
    }

    // ---- локальный режим и отказ обеих дорожек -------------------------------

    /// Локальный режим считает на этой же машине и на шлюз не ходит, поэтому
    /// требовать его адрес и ключ нельзя.
    #[test]
    fn локальный_режим_не_требует_параметров_сервера() {
        assert_eq!(
            параметры_сервера(transcribe::Mode::Local, None, None),
            Ok((String::new(), String::new()))
        );
    }

    /// Шлюз без настроек — по-прежнему отказ, а не пустые строки: иначе
    /// запрос уйдёт в никуда и человек увидит сетевую ошибку вместо понятного
    /// «настройте шлюз».
    #[test]
    fn шлюз_без_настроек_отказывает() {
        assert!(параметры_сервера(transcribe::Mode::Gateway, None, None).is_err());
        assert!(параметры_сервера(
            transcribe::Mode::Gateway,
            Some("   ".to_string()),
            Some("k".to_string())
        )
        .is_err());
        assert!(параметры_сервера(
            transcribe::Mode::Gateway,
            Some("http://localhost:8080".to_string()),
            None
        )
        .is_err());
    }

    /// whisper-server ключа не имеет: нужен только адрес, введённый ключ
    /// игнорируется, а не уходит в запрос.
    #[test]
    fn whisper_cpp_требует_только_адрес() {
        assert_eq!(
            параметры_сервера(
                transcribe::Mode::WhisperCpp,
                Some("http://127.0.0.1:8178/".to_string()),
                None
            ),
            Ok(("http://127.0.0.1:8178".to_string(), String::new()))
        );
        assert_eq!(
            параметры_сервера(
                transcribe::Mode::WhisperCpp,
                Some("http://127.0.0.1:8178".to_string()),
                Some("лишний".to_string())
            ),
            Ok(("http://127.0.0.1:8178".to_string(), String::new()))
        );
        let err = параметры_сервера(transcribe::Mode::WhisperCpp, None, None).unwrap_err();
        assert!(err.contains("whisper"), "{err}");
    }

    /// Хвостовой слеш и пробелы срезаются здесь, а не у места вызова: путь
    /// (`/v1/...` или `/inference`) дописывает клиент, и `.../` дал бы двойной слеш.
    #[test]
    fn шлюз_чистит_пробелы_и_хвостовой_слеш() {
        assert_eq!(
            параметры_сервера(
                transcribe::Mode::Gateway,
                Some("  http://localhost:8080/  ".to_string()),
                Some("  секрет  ".to_string())
            ),
            Ok(("http://localhost:8080".to_string(), "секрет".to_string()))
        );
    }

    /// Когда обе дорожки упали одинаково, человеку уходит один ключ, а не
    /// склейка из двух одинаковых половин: в локальном режиме без движка обе
    /// возвращают ровно `local.notWired`, и интерфейс переводит его как есть
    /// (докблок `local::LocalError`). Склейка ключом уже не является и до
    /// перевода не доживёт — на экране оказалась бы сырая строка.
    #[test]
    fn одинаковый_отказ_обеих_дорожек_доезжает_одним_ключом() {
        assert_eq!(
            сообщение_обеих_неудач("local.notWired", "local.notWired"),
            "local.notWired"
        );
    }

    /// Разные причины не схлопываются: видны обе, иначе непонятно, что чинить.
    #[test]
    fn разные_отказы_дорожек_показываются_обе() {
        let msg = сообщение_обеих_неудач("сеть отвалилась", "шлюз ответил 413");
        assert!(msg.contains("сеть отвалилась"), "{msg}");
        assert!(msg.contains("шлюз ответил 413"), "{msg}");
    }

    /// `trash` на Windows требует явно выбранную модель COM: в его
    /// `windows.rs` стоит НАМЕРЕННАЯ ошибка компиляции, если не задана ни
    /// `coinit_multithreaded`, ни `coinit_apartmentthreaded`. Обе входят в
    /// `default` крейта, а у нас `default-features = false` — и вместе с
    /// умолчаниями срезается COM.
    ///
    /// Тест читает манифест, а не полагается на сборку: ошибка спрятана за
    /// `cfg(windows)`, поэтому ни `cargo test` на macOS, ни ревью диффа её не
    /// увидят — красным станет только Windows-раннер, и через девять минут
    /// компиляции. Здесь она падает сразу и на любой платформе.
    #[test]
    fn trash_объявлен_с_моделью_com_для_windows() {
        const CARGO_TOML: &str = include_str!("../Cargo.toml");
        let строка = CARGO_TOML
            .lines()
            .find(|l| l.trim_start().starts_with("trash"))
            .expect("зависимость `trash` пропала из src-tauri/Cargo.toml");
        assert!(
            строка.contains("coinit_apartmentthreaded") || строка.contains("coinit_multithreaded"),
            "\n\
             В src-tauri/Cargo.toml у `trash` не осталось модели COM:\n\
             \x20   {строка}\n\
             \n\
             На Windows это не предупреждение, а отказ сборки:\n\
             \x20   error[E0070]: invalid left-hand side of assignment\n\
             \x20   trash-5.2.6/src/windows.rs:278\n\
             \n\
             Вернуть одну из фич (крейт по умолчанию берёт первую):\n\
             \x20   features = [\"coinit_apartmentthreaded\"]\n"
        );
    }

    /// `productName` в `tauri.conf.json` задаёт имя собранного бандла, а
    /// `scripts/check-tap-lazy-bind.sh` ищет бинарь внутри него по этому пути.
    /// Переименование приложения ломает скрипт молча: он просто не найдёт файл
    /// — причём только на macOS и только когда кто-то решит его запустить, а
    /// README предлагает эту команду постороннему человеку.
    #[test]
    fn скрипт_проверки_бандла_знает_текущее_имя_приложения() {
        const CONF: &str = include_str!("../tauri.conf.json");
        const SCRIPT: &str = include_str!("../../scripts/check-tap-lazy-bind.sh");
        let conf: serde_json::Value =
            serde_json::from_str(CONF).expect("tauri.conf.json обязан быть валидным JSON");
        let имя = conf["productName"]
            .as_str()
            .expect("productName в tauri.conf.json");
        assert!(
            SCRIPT.contains(&format!("{имя}.app")),
            "\n\
             scripts/check-tap-lazy-bind.sh ищет бандл не под тем именем.\n\
             \n\
             productName в tauri.conf.json: {имя}\n\
             значит собирается:              {имя}.app\n\
             \n\
             Поправить DEFAULT_BIN в скрипте — иначе `npm run check-tap-lazy-bind`\n\
             из README не найдёт файл и упадёт на постороннем человеке.\n"
        );
    }
}
