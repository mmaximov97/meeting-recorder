//! Детект на macOS: два сигнала, и оба читаются без открытия устройств.
//!
//! 1. Известные процессы звонилок (`MeetingDetector::poll`, список ниже).
//! 2. Кто держит микрофон (`MacDetector::input_holders`): список аудио-процессов
//!    Core Audio и флаг `kAudioProcessPropertyIsRunningInput` у каждого. Это
//!    метаданные HAL — ни устройство, ни поток здесь не открываются, поэтому
//!    оранжевый индикатор микрофона от опроса не загорается.
//!
//! Встреча — это звонилка, которая САМА держит микрофон, или браузер с
//! микрофоном при звонке в Google Meet, который видит расширение (см.
//! [`attribute`]). Решение с терпением принимает `audio::Detect::gate`
//! (src-tauri). До 30.11.2026 хватало «звонилка открыта И микрофон держит кто
//! угодно» — и звонок в Meet при открытом Slack становился «звонком в Slack».
//!
//! # Почему не уровень системного звука (было до 2026-09-11)
//!
//! Раньше вторым сигналом был уровень системного звука. Мерить его было не из
//! чего, кроме процесс-тапа, поэтому тап жил весь процесс — а его агрегат
//! открывал вход устройства вывода. На гарнитуре с микрофоном (SteelSeries
//! Arctis Nova 5, AirPods) это значило «приложение слушает микрофон всё время»:
//! оранжевый индикатор горел, пока приложение запущено. Отключить входные
//! потоки агрегата не выходит (см. maven.de, «CoreAudio taps for dummies»).
//!
//! # Почему не `kAudioDevicePropertyDeviceIsRunningSomewhere`
//!
//! Свойство уровня устройства: оно `true`, когда у гарнитуры работает хотя бы
//! выход, то есть на любой музыке. И у Apple есть известная ошибка — на
//! Bluetooth-микрофонах оно не срабатывает. Флаг по процессам лишён обоих
//! недостатков; проверено на USB-гарнитуре и встроенном микрофоне.

use objc2_core_audio::{
    kAudioHardwarePropertyProcessObjectList, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject,
    kAudioProcessPropertyIsRunningInput, kAudioProcessPropertyPID, AudioObjectGetPropertyData,
    AudioObjectGetPropertyDataSize, AudioObjectID, AudioObjectPropertyAddress,
};
use std::ptr::{null, NonNull};
use sysinfo::{Pid, ProcessRefreshKind, RefreshKind, System, UpdateKind};

/// Звонилки с собственным приложением: имя процесса — надёжный признак, ни с
/// чем не путается. Сверка точным равенством, а не подстрокой: у Discord рядом
/// живут `Discord Helper` и `Discord Helper (Renderer)`, и по подстроке один
/// открытый Discord давал бы три «сессии» с разными pid.
///
/// **Google Meet сюда добавить нельзя.** Встреча в Meet — вкладка браузера, и
/// имя процесса у неё «Google Chrome» / «Arc» / «Safari», то есть ровно то же,
/// что у почты и у YouTube. Гейт по чужому микрофону (`audio::Detect::gate`)
/// от этого не спасает: браузер держит микрофон и в голосовом поиске, и в
/// диктовке, — любая такая минута поднимала бы вопрос «записать встречу?».
/// См. тест `встреча_в_google_meet_не_ловится_по_имени_процесса`.
const KNOWN_MEETING_PROCESSES: &[&str] = &["zoom.us", "Microsoft Teams", "Slack", "Discord"];

pub fn is_known_meeting_process(name: &str) -> bool {
    KNOWN_MEETING_PROCESSES.contains(&name)
}

/// Чистая часть второго сигнала: держит ли вход хоть один процесс, кроме `me`.
///
/// `procs` — пары `(pid, IsRunningInput)`. Свой pid отбрасывается обязательно:
/// в `Armed` и в записи микрофон держим мы сами (и cpal-поток, и агрегат тапа
/// числятся за нашим процессом), и без фильтра звонок никогда не кончился бы —
/// та же ловушка, что у `first_foreign_session` в `src/app.rs`.
pub fn others_capturing_input(procs: &[(u32, bool)], me: u32) -> bool {
    procs.iter().any(|&(pid, running)| running && pid != me)
}

/// Процесс, который прямо сейчас держит микрофон, и программа, к которой он
/// относится (см. [`app_of_path`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputHolder {
    pub pid: u32,
    pub app: String,
}

/// Программа по пути к исполняемому файлу — имя самого внешнего `.app`.
///
/// Звук у Chrome, Slack и Discord пишет не главный процесс, а хелпер, который
/// лежит внутри основного бандла: `…/Slack.app/…/Slack Helper.app/…`. Внешний
/// бандл и есть программа, которую видит человек и которую ищет
/// [`is_known_meeting_process`]. `None` — путь не из бандла (демоны, консольные
/// утилиты).
pub fn app_of_path(path: &str) -> Option<String> {
    path.split('/')
        .find_map(|часть| часть.strip_suffix(".app"))
        .filter(|имя| !имя.is_empty())
        .map(str::to_string)
}

/// Браузеры, в которых работает расширение MeetRec для Google Meet
/// (`extension/meet`). Имена — как у бандлов в `/Applications`.
const BROWSERS: &[&str] = &[
    "Google Chrome",
    "Google Chrome Beta",
    "Chromium",
    "Microsoft Edge",
    "Brave Browser",
    "Arc",
    "Vivaldi",
    "Yandex",
];

pub fn is_browser(app: &str) -> bool {
    BROWSERS.contains(&app)
}

/// Имя сессии звонка в Google Meet: отдельного процесса у него нет, его
/// создаёт [`attribute`] по сигналу расширения.
pub const MEET_SESSION: &str = "Google Meet";

/// Какой из звонков держит микрофон.
///
/// `running` — открытые звонилки ([`MeetingDetector::poll`]), `holders` — кто
/// держит микрофон, кроме нас, `meet_call` — расширение видит идущий звонок в
/// Google Meet.
///
/// Возвращает те же сессии, но звонок с микрофоном первым (по нему называется
/// запись), и признак «звонок держит микрофон» для гейта `audio::Detect`.
///
/// Раньше второй сигнал был «микрофон держит кто угодно»: звонок в Meet в
/// Chrome при открытом Slack становился «звонком в Slack», а диктовка или
/// любой другой захват продлевали его. 30.11.2026 вопрос «Записать Slack?»
/// из-за этого провисел с 10:58 до 15:00. Теперь звонилка должна держать
/// микрофон сама, а браузер — только при звонке, который видит расширение.
///
/// Звонок Meet остаётся в списке и с отпущенным микрофоном, пока расширение его
/// видит: так mute в Meet проходит через то же терпение гейта, что и mute в
/// Zoom (сессия есть, микрофон свободен).
pub fn attribute(
    running: Vec<super::MicSession>,
    holders: &[InputHolder],
    meet_call: bool,
) -> (Vec<super::MicSession>, bool) {
    let держит = |имя: &str| holders.iter().any(|h| h.app == имя);
    let (mut с_микрофоном, остальные): (Vec<_>, Vec<_>) =
        running.into_iter().partition(|s| держит(&s.process_name));
    let браузер = holders.iter().find(|h| is_browser(&h.app));
    let busy = !с_микрофоном.is_empty() || (meet_call && браузер.is_some());
    // Порядок: звонилки с микрофоном, потом Meet, потом просто открытые. Если
    // микрофон держит и Zoom, и браузер с Meet, запись назовётся по Zoom: он
    // держит микрофон сам, а не через вкладку.
    if meet_call {
        с_микрофоном.push(super::MicSession {
            pid: браузер.map_or(0, |h| h.pid),
            process_name: MEET_SESSION.to_string(),
        });
    }
    с_микрофоном.extend(остальные);
    (с_микрофоном, busy)
}

/// Идёт ли звонок Meet на этом опросе и почему.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeetCall {
    No,
    /// Расширение видит звонок.
    Seen,
    /// Расширение молчит, но браузер, в котором звонок шёл, держит микрофон.
    HeldByMic(String),
}

impl MeetCall {
    pub fn on(&self) -> bool {
        *self != MeetCall::No
    }
}

/// Звонок Meet начинается по расширению, а кончается, когда браузер отпустил
/// микрофон, — как у Zoom.
///
/// 01.12.2026 расширение 76 с не видело на странице ни одной плитки участника
/// (Meet перестроил экран) и молчало. Через 15 с `call_in_progress` погас,
/// через минуту терпения гейта запись встала — за 7 с до того, как человек
/// включил микрофон и ответил. Chrome всё это время держал микрофон: звонок
/// шёл. Расширение смотрит на разметку страницы, и такие паузы у него будут
/// ещё; микрофон браузера отпускается только с концом звонка.
///
/// Начать звонок одним микрофоном браузера по-прежнему нельзя (голосовой
/// поиск, диктовка — см. [`attribute`]): защёлка взводится, только пока
/// расширение звонок видит, и снимается, как только тот браузер отпустил
/// микрофон.
#[derive(Debug, Default)]
pub struct MeetLatch {
    browser: Option<String>,
}

impl MeetLatch {
    /// `extension` — расширение видит звонок (`meet_names::call_in_progress`).
    pub fn step(&mut self, extension: bool, holders: &[InputHolder]) -> MeetCall {
        if extension {
            if let Some(h) = holders.iter().find(|h| is_browser(&h.app)) {
                self.browser = Some(h.app.clone());
            }
            return MeetCall::Seen;
        }
        match self.browser.take() {
            Some(b) if holders.iter().any(|h| h.app == b) => {
                self.browser = Some(b.clone());
                MeetCall::HeldByMic(b)
            }
            _ => MeetCall::No,
        }
    }

    /// Взведена ли: тогда держателей микрофона надо спрашивать, даже когда
    /// расширение молчит и звонилок не видно.
    pub fn armed(&self) -> bool {
        self.browser.is_some()
    }
}

/// Без полей: `sysinfo::System::refresh_processes` требует `&mut self`, а
/// `MeetingDetector::poll` даёт только `&self` — хранить `System` между
/// опросами и мутировать его через `RefCell` ради этого не стоит: пришлось
/// бы городить внутреннюю изменяемость ради экономии, которая на POLL_INTERVAL
/// в 2с не измерима. `new()` при этом не лишний: он даёт точку конструирования,
/// симметричную `WindowsDetector::new()`, и именно её зовёт `audio::run()`.
pub struct MacDetector;

impl MacDetector {
    pub fn new() -> Self {
        Self
    }

    /// Держит ли микрофон какой-нибудь процесс, кроме `me`.
    ///
    /// Читает только свойства объектов-процессов HAL
    /// (`kAudioHardwarePropertyProcessObjectList`, macOS 14+; ниже 14.4 мы и
    /// так не запускаемся). Ничего не открывает — индикатор микрофона от этого
    /// вызова не загорается.
    ///
    /// Процесс, пропавший между чтением списка и чтением его свойств, — не
    /// ошибка, а обычная гонка: такой объект пропускается. Ошибкой считается
    /// только отказ в самом списке.
    /// Кто держит микрофон, кроме `me`, и какой программе он принадлежит.
    ///
    /// Те же метаданные HAL, что у [`Self::mic_in_use_by_others`], плюс путь к
    /// исполняемому файлу каждого такого процесса. Путь, который не прочитать
    /// (чужой пользователь, процесс уже вышел), даёт имя процесса вместо
    /// программы — звонилкой оно всё равно не окажется.
    pub fn input_holders(&self, me: u32) -> Result<Vec<InputHolder>, super::DetectError> {
        let pids: Vec<u32> = process_objects()?
            .into_iter()
            .filter_map(|p| {
                let running = read_u32(p, kAudioProcessPropertyIsRunningInput)? != 0;
                let pid = read_u32(p, kAudioProcessPropertyPID)?;
                (running && pid != me).then_some(pid)
            })
            .collect();
        if pids.is_empty() {
            return Ok(Vec::new());
        }
        let sys = System::new_with_specifics(
            RefreshKind::new().with_processes(ProcessRefreshKind::new().with_exe(UpdateKind::OnlyIfNotSet)),
        );
        Ok(pids
            .into_iter()
            .map(|pid| {
                let p = sys.process(Pid::from_u32(pid));
                let app = p
                    .and_then(|p| p.exe())
                    .and_then(|exe| app_of_path(&exe.to_string_lossy()))
                    .or_else(|| p.map(|p| p.name().to_string_lossy().to_string()))
                    .unwrap_or_else(|| format!("pid {pid}"));
                InputHolder { pid, app }
            })
            .collect())
    }

    pub fn mic_in_use_by_others(&self, me: u32) -> Result<bool, super::DetectError> {
        let procs: Vec<(u32, bool)> = process_objects()?
            .into_iter()
            .filter_map(|p| {
                let running = read_u32(p, kAudioProcessPropertyIsRunningInput)? != 0;
                let pid = read_u32(p, kAudioProcessPropertyPID)?;
                Some((pid, running))
            })
            .collect();
        Ok(others_capturing_input(&procs, me))
    }
}

fn addr(selector: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    }
}

fn check(status: i32, what: &'static str) -> Result<(), super::DetectError> {
    if status == 0 {
        Ok(())
    } else {
        Err(super::DetectError::CoreAudio { what, status })
    }
}

/// Все объекты-процессы, которые HAL сейчас знает.
fn process_objects() -> Result<Vec<AudioObjectID>, super::DetectError> {
    const WHAT: &str = "kAudioHardwarePropertyProcessObjectList";
    let system = kAudioObjectSystemObject as AudioObjectID;
    let mut a = addr(kAudioHardwarePropertyProcessObjectList);
    let mut size: u32 = 0;
    check(
        unsafe { AudioObjectGetPropertyDataSize(system, NonNull::from(&mut a), 0, null(), NonNull::from(&mut size)) },
        WHAT,
    )?;
    // Запас на процессы, появившиеся между двумя вызовами: HAL заполнит сколько
    // влезет и честно вернёт в `size`, сколько записал.
    let n = size as usize / std::mem::size_of::<AudioObjectID>() + 8;
    let mut ids: Vec<AudioObjectID> = vec![0; n];
    let mut size = (n * std::mem::size_of::<AudioObjectID>()) as u32;
    check(
        unsafe {
            AudioObjectGetPropertyData(
                system,
                NonNull::from(&mut a),
                0,
                null(),
                NonNull::from(&mut size),
                NonNull::from(&mut ids[0]).cast(),
            )
        },
        WHAT,
    )?;
    ids.truncate(size as usize / std::mem::size_of::<AudioObjectID>());
    Ok(ids)
}

/// 32-битное свойство объекта. `None` — объект не ответил (обычно: процесс
/// уже завершился).
fn read_u32(obj: AudioObjectID, selector: u32) -> Option<u32> {
    let mut a = addr(selector);
    let mut v: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            obj,
            NonNull::from(&mut a),
            0,
            null(),
            NonNull::from(&mut size),
            NonNull::from(&mut v).cast(),
        )
    };
    (status == 0).then_some(v)
}

impl super::MeetingDetector for MacDetector {
    fn poll(&self) -> Result<Vec<super::MicSession>, super::DetectError> {
        let sys = System::new_with_specifics(RefreshKind::new().with_processes(ProcessRefreshKind::new()));
        Ok(sys
            .processes()
            .values()
            .filter(|p| is_known_meeting_process(&p.name().to_string_lossy()))
            .map(|p| super::MicSession {
                pid: p.pid().as_u32(),
                process_name: p.name().to_string_lossy().to_string(),
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detector::MicSession;

    fn открыта(pid: u32, имя: &str) -> MicSession {
        MicSession { pid, process_name: имя.to_string() }
    }

    fn держит(pid: u32, app: &str) -> InputHolder {
        InputHolder { pid, app: app.to_string() }
    }

    fn имена(сессии: &[MicSession]) -> Vec<&str> {
        сессии.iter().map(|s| s.process_name.as_str()).collect()
    }

    #[test]
    fn программа_по_пути_хелпера_это_внешний_бандл() {
        assert_eq!(
            app_of_path("/Applications/Slack.app/Contents/Frameworks/Slack Helper.app/Contents/MacOS/Slack Helper"),
            Some("Slack".into())
        );
        assert_eq!(
            app_of_path(
                "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Versions/131.0/Helpers/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper"
            ),
            Some("Google Chrome".into())
        );
        assert_eq!(app_of_path("/Applications/zoom.us.app/Contents/MacOS/zoom.us"), Some("zoom.us".into()));
        assert_eq!(app_of_path("/usr/libexec/corespeechd"), None);
        assert_eq!(app_of_path(""), None);
    }

    /// Ровно 30.11.2026: Slack открыт, Meet идёт в Chrome. Раньше это был
    /// «звонок в Slack».
    #[test]
    fn meet_в_chrome_при_открытом_slack_это_meet() {
        let (сессии, busy) = attribute(
            vec![открыта(10, "Slack")],
            &[держит(20, "Google Chrome")],
            true,
        );
        assert!(busy);
        assert_eq!(имена(&сессии), ["Google Meet", "Slack"]);
        assert_eq!(сессии[0].pid, 20, "сессия Meet — процесс браузера с микрофоном");
    }

    /// Расширение звонка не видит (не установлено или вкладка не Meet): браузер
    /// с микрофоном — не повод. Так было задумано и раньше (голосовой поиск,
    /// диктовка в браузере).
    #[test]
    fn браузер_с_микрофоном_без_звонка_meet_не_звонок() {
        let (_, busy) = attribute(vec![открыта(10, "Slack")], &[держит(20, "Google Chrome")], false);
        assert!(!busy);
    }

    /// Вторая половина 30.11.2026: диктовка и другие программы с микрофоном не
    /// продлевают и не начинают звонок открытой звонилки.
    #[test]
    fn чужая_программа_с_микрофоном_не_делает_звонок_в_slack() {
        let (сессии, busy) = attribute(vec![открыта(10, "Slack")], &[держит(30, "OpenWhispr")], false);
        assert!(!busy);
        assert_eq!(имена(&сессии), ["Slack"], "сессия остаётся — терпение гейта решает само");
    }

    #[test]
    fn звонилка_сама_держит_микрофон() {
        let (сессии, busy) = attribute(
            vec![открыта(10, "Slack"), открыта(11, "zoom.us")],
            &[держит(12, "zoom.us")],
            false,
        );
        assert!(busy);
        assert_eq!(имена(&сессии), ["zoom.us", "Slack"], "по звонилке с микрофоном называется запись");
    }

    /// Mute в Meet может отпустить микрофон: звонок не пропадает, пока его видит
    /// расширение, — дальше решает терпение гейта, как при mute в Zoom.
    #[test]
    fn meet_без_микрофона_остаётся_сессией_но_не_держит() {
        let (сессии, busy) = attribute(Vec::new(), &[], true);
        assert!(!busy);
        assert_eq!(имена(&сессии), ["Google Meet"]);
    }

    #[test]
    fn zoom_с_микрофоном_важнее_meet() {
        let (сессии, busy) = attribute(
            vec![открыта(11, "zoom.us")],
            &[держит(12, "zoom.us"), держит(20, "Google Chrome")],
            true,
        );
        assert!(busy);
        assert_eq!(имена(&сессии), ["zoom.us", "Google Meet"]);
    }

    /// Ровно 01.12.2026: расширение 76 с не видело плиток и молчало, Chrome
    /// всё это время держал микрофон. Звонок обязан идти дальше.
    #[test]
    fn meet_держится_микрофоном_браузера_пока_расширение_молчит() {
        let chrome = [держит(20, "Google Chrome")];
        let mut защёлка = MeetLatch::default();
        assert_eq!(защёлка.step(true, &chrome), MeetCall::Seen);
        for опрос in 0..38 {
            assert_eq!(
                защёлка.step(false, &chrome),
                MeetCall::HeldByMic("Google Chrome".into()),
                "опрос {опрос}: расширение молчит, а Chrome держит микрофон — звонок идёт"
            );
        }
        assert_eq!(защёлка.step(true, &chrome), MeetCall::Seen, "расширение вернулось");
    }

    /// Конец звонка — браузер отпустил микрофон. После этого его новый захват
    /// без расширения звонком не считается: защёлка снята.
    #[test]
    fn браузер_отпустил_микрофон_и_звонок_кончился() {
        let chrome = [держит(20, "Google Chrome")];
        let mut защёлка = MeetLatch::default();
        защёлка.step(true, &chrome);
        assert_eq!(защёлка.step(false, &[]), MeetCall::No);
        assert_eq!(защёлка.step(false, &chrome), MeetCall::No, "диктовка после звонка — не звонок");
    }

    /// Без звонка, который видело расширение, браузер с микрофоном — не повод
    /// (голосовой поиск, диктовка). Защёлка этого не меняет.
    #[test]
    fn без_расширения_браузер_с_микрофоном_звонок_не_начинает() {
        let mut защёлка = MeetLatch::default();
        assert_eq!(защёлка.step(false, &[держит(20, "Google Chrome")]), MeetCall::No);
    }

    /// Mute в Meet может отпустить микрофон, пока расширение звонок видит:
    /// защёлка остаётся за браузером, в котором звонок шёл.
    #[test]
    fn mute_при_живом_расширении_не_снимает_защёлку() {
        let chrome = [держит(20, "Google Chrome")];
        let mut защёлка = MeetLatch::default();
        защёлка.step(true, &chrome);
        assert_eq!(защёлка.step(true, &[]), MeetCall::Seen);
        assert_eq!(защёлка.step(false, &chrome), MeetCall::HeldByMic("Google Chrome".into()));
    }

    /// Микрофон держит другой браузер — это не тот звонок.
    #[test]
    fn другой_браузер_с_микрофоном_звонок_не_продлевает() {
        let mut защёлка = MeetLatch::default();
        защёлка.step(true, &[держит(20, "Google Chrome")]);
        assert_eq!(защёлка.step(false, &[держит(30, "Arc")]), MeetCall::No);
    }

    #[test]
    #[ignore = "живой Core Audio: cargo test -- --ignored держатели"]
    fn держатели_микрофона_читаются() {
        let держатели = MacDetector::new().input_holders(std::process::id()).expect("список процессов");
        eprintln!("держат микрофон: {держатели:?}");
    }

    #[test]
    fn zoom_известная_звонилка() {
        assert!(is_known_meeting_process("zoom.us"));
    }

    #[test]
    fn teams_известная_звонилка() {
        assert!(is_known_meeting_process("Microsoft Teams"));
    }

    #[test]
    fn slack_известная_звонилка() {
        assert!(is_known_meeting_process("Slack"));
    }

    #[test]
    fn discord_известная_звонилка() {
        assert!(is_known_meeting_process("Discord"));
    }

    /// Вспомогательные процессы Discord не должны считаться отдельными
    /// сессиями: один открытый Discord — одна звонилка, а не три.
    #[test]
    fn хелперы_discord_не_считаются_звонилкой() {
        for h in [
            "Discord Helper",
            "Discord Helper (Renderer)",
            "Discord Helper (GPU)",
        ] {
            assert!(
                !is_known_meeting_process(h),
                "{h} — вспомогательный процесс, не звонилка"
            );
        }
    }

    /// Фиксирует решение, а не поведение кода: Google Meet по имени процесса
    /// не ловится и ловиться не будет. Вкладка Meet неотличима от вкладки с
    /// почтой — процесс у них общий. Если этот тест кто-то «починит», добавив
    /// браузер в список, приложение начнёт спрашивать «записать встречу?» на
    /// каждой диктовке в браузере.
    #[test]
    fn встреча_в_google_meet_не_ловится_по_имени_процесса() {
        for b in [
            "Google Chrome",
            "Google Chrome Helper (Renderer)",
            "Arc",
            "Safari",
        ] {
            assert!(!is_known_meeting_process(b), "{b} — браузер, а не звонилка");
        }
    }

    #[test]
    fn обычный_процесс_не_звонилка() {
        assert!(!is_known_meeting_process("Finder"));
        assert!(!is_known_meeting_process("Safari"));
    }

    /// Браузеры сознательно не в списке: они открыты почти всегда независимо
    /// от звонков (см. «Отказы» в дизайн-документе) — включи их, и эвристика
    /// «известный процесс» перестанет что-либо фильтровать.
    #[test]
    fn браузеры_не_считаются_известной_звонилкой() {
        for b in ["Google Chrome", "Safari", "Firefox", "Arc"] {
            assert!(!is_known_meeting_process(b), "{b} не должен считаться звонилкой");
        }
    }

    #[test]
    fn пустое_имя_не_звонилка() {
        assert!(!is_known_meeting_process(""));
    }

    // ---- второй сигнал: чужой захват микрофона -----------------------------

    const МЫ: u32 = 4242;

    #[test]
    fn никто_не_держит_вход_значит_микрофон_свободен() {
        assert!(!others_capturing_input(&[], МЫ));
        assert!(!others_capturing_input(&[(1, false), (2, false)], МЫ));
    }

    #[test]
    fn чужой_захват_входа_это_сигнал() {
        assert!(others_capturing_input(&[(1, false), (777, true)], МЫ));
    }

    /// Гвоздь: в `Armed` и в записи вход держим мы сами (микрофон и агрегат
    /// тапа). Засчитай себя — и звонок не кончился бы никогда.
    #[test]
    fn собственный_захват_не_считается() {
        assert!(!others_capturing_input(&[(МЫ, true)], МЫ));
        assert!(!others_capturing_input(&[(МЫ, true), (1, false)], МЫ));
    }

    #[test]
    fn чужой_захват_виден_и_рядом_с_нашим() {
        assert!(others_capturing_input(&[(МЫ, true), (777, true)], МЫ));
    }

    /// Живой вызов: только метаданные HAL, ни одного устройства не открывает,
    /// поэтому безопасен на любой машине с `cargo test`. Результат зависит от
    /// того, что сейчас запущено, — проверяется лишь то, что список читается.
    #[test]
    fn список_аудио_процессов_читается() {
        MacDetector::new()
            .mic_in_use_by_others(std::process::id())
            .expect("kAudioHardwarePropertyProcessObjectList обязан читаться на macOS 14.4+");
    }
}
