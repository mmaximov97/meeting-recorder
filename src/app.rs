//! Оркестратор: связывает детектор, машину состояний, кольцо и запись на диск.
//!
//! Здесь нет ни ввода, ни вывода в консоль сверх логов — консольный цикл живёт
//! в `main.rs`, а в Task 7 его заменит GUI. `App` про это знать не должен:
//! наружу торчат только `on_event` (событие → действие) и `pump_audio`
//! (перелить накопленное аудио туда, куда велит состояние).
//!
//! # Почему захват и дорожки спрятаны за трейтами
//!
//! [`AudioIo`] и [`SinkFactory`] существуют ровно ради тестов. Инварианты, на
//! которых держится вся задача — «`FinalizeDone` уходит в машину даже при
//! ошибке закрытия», «финализируются обе дорожки, даже если запись хвоста в
//! первую провалилась», «микрофон отпускается на отказе» — все до одного
//! проявляются ТОЛЬКО на пути ошибки. Живой `cpal` и живой `hound` по команде
//! не падают, поэтому без подставного бэкенда эти ветки не выполняются в
//! тестах ни разу: код верен, покрытие нулевое, и любая «причёсывающая»
//! правка остаётся зелёной. Фейки в тестах умеют падать в нужной точке —
//! этого достаточно, чтобы каждый инвариант ловил свою мутацию.

#[cfg(target_os = "windows")]
use crate::capture::{build_loopback_capture, start_silence};
use crate::capture::{build_mic_capture, DeviceChoice};
use crate::detector::MicSession;
use crate::muted_speech::MutedSpeech;
use crate::ringbuf::RingBuffer;
use crate::session::{Action, Event, SessionMachine, State};
use crate::storage::{month_dir, recording_filename, Track, WavSink, SAMPLE_RATE};
use chrono::{DateTime, Local};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::time::Instant;

/// Сколько подряд пустых тиков system-дорожки считать обрывом потока, а не
/// паузой в разговоре.
///
/// Тиками, а не временем: `pump_audio` не знает и не обязан знать свой
/// период (200 мс сейчас — деталь `main.rs`/`tray.rs`, не ядра), а секунды
/// пришлось бы либо мерить через `Instant` (нечем подменить в тесте без
/// сна на реальные 5 секунд), либо протаскивать период тика в `App` отдельным
/// параметром ради одной этой проверки. Счётчик тиков решает оба вопроса разом
/// и проверяется в тесте без единого сна.
///
/// Число выбрано не произвольно: пока держится тихий render-поток
/// (`start_silence`), loopback обязан отдавать пакет на каждый тик, даже
/// когда все молчат — см. докблок `start_silence` в `capture/mod.rs`. Пустой
/// `Vec` там, где эндпоинт держат живым специально, — это мёртвый поток, а не
/// тишина в разговоре. 25 тиков (~5 секунд при типичном периоде 200 мс) —
/// заметно быстрее, чем узнать о пропаже из целиком пропавшей встречи, и
/// достаточно редко, чтобы не дёргать переподключение на честном единичном
/// пропуске буфера.
const SYS_WATCHDOG_TICKS: u32 = 25;

/// Сколько тиков подряд микрофон может не присылать ни сэмпла, прежде чем
/// его поток откроется заново. Тот же порог, что у system-дорожки: живой
/// микрофон отдаёт пакет на каждый тик и в тишине — тишина в разговоре это
/// нули, а не пустота.
///
/// 30.11.2026 поток микрофона, открытый в 10:58, не отдал ни сэмпла до 15:33,
/// и голос владельца за 15:00–15:33 пропал из записи.
const MIC_WATCHDOG_TICKS: u32 = 25;

/// Потолок паузы между попытками, если микрофон так и не ожил (~1 минута):
/// каждая неудачная попытка удваивает ожидание, чтобы мёртвый микрофон не
/// писал в журнал каждые 5 секунд часами.
const MIC_WATCHDOG_MAX_TICKS: u32 = 300;

/// Дыра в дорожке короче этого — обычный разброс между пакетами, а не обрыв.
const GAP_MIN: std::time::Duration = std::time::Duration::from_secs(1);

const RING_SECONDS: usize = 30;
const RING_CAPACITY: usize = SAMPLE_RATE as usize * RING_SECONDS;

/// Тишина на месте обрыва дорожки.
///
/// Дорожка пишется тем, что пришло из потока. Если поток замолкает (а не
/// присылает нули), дорожка отстаёт от второй на всю длину обрыва, и при
/// склейке расшифровки по времени всё после обрыва съезжает: 30.11.2026 голос
/// владельца из 15:33 встал бы в 15:00. Поэтому обрыв заполняется нулями —
/// обе дорожки остаются привязаны к часам записи.
///
/// Отличить обрыв от задержки самого цикла помогает длина пришедшего пакета:
/// если цикл стоял 3 с, в каналах накопились те же 3 с звука, и вставлять
/// нечего. Вставляется только то, чего не пришло.
#[derive(Debug, Default)]
struct GapFill {
    /// Когда пришёл последний пакет. `None` — дорожка сейчас не пишется.
    last: Option<Instant>,
}

impl GapFill {
    fn start(&mut self, now: Instant) {
        self.last = Some(now);
    }

    fn stop(&mut self) {
        self.last = None;
    }

    /// Сколько нулей поставить ПЕРЕД пакетом из `got` сэмплов, пришедшим в `now`.
    fn before(&mut self, got: usize, now: Instant) -> usize {
        if got == 0 {
            return 0;
        }
        let zeros = self.missing(got, now);
        self.last = Some(now);
        zeros
    }

    /// Сколько нулей дописать в конец, если дорожка молчит до самого стопа.
    fn tail(&self, now: Instant) -> usize {
        self.missing(0, now)
    }

    fn missing(&self, got: usize, now: Instant) -> usize {
        let Some(last) = self.last else { return 0 };
        let gap = now.saturating_duration_since(last);
        if gap < GAP_MIN {
            return 0;
        }
        let не_пришло = gap.as_secs_f64() - got as f64 / SAMPLE_RATE as f64;
        // Меньше полусекунды — неточность часов, а не обрыв.
        if не_пришло < 0.5 {
            return 0;
        }
        (не_пришло * SAMPLE_RATE as f64).round() as usize
    }
}

/// Сколько суффиксов перебрать, прежде чем сдаться (см. `free_name_pair`).
/// Тысяча записей в одну минуту — это уже не коллизия, а сломанные часы или
/// зацикленный вызывающий; честная ошибка лучше бесконечного цикла.
const MAX_SEQ: u32 = 1000;

type Res<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// Одна дорожка, открытая на запись.
///
/// `finalize` забирает `Box<Self>`, а не `self`: дорожка обязана потребляться
/// (после финализации писать некуда), но трейт должен остаться объектно
/// безопасным — `App` держит `Option<Box<dyn Sink>>`.
pub trait Sink {
    fn write(&mut self, samples: &[i16]) -> Res;
    /// Дописывает WAV-заголовок с реальной длиной. Без него файл играет тишину.
    fn finalize(self: Box<Self>) -> Res<PathBuf>;
}

/// Открывает дорожки записи. Отдельно от [`Sink`], потому что имя файла
/// подбирается на каждую запись заново (см. `free_name_pair`).
pub trait SinkFactory {
    fn create(&self, dir: &Path, filename: &str) -> Res<Box<dyn Sink>>;

    /// Пишет файл-спутник `<base>.meta.json` рядом с дорожками — длительность
    /// записи, которая переживает автоочистку звука (см. `retention.rs`: та
    /// трогает только `.wav`). Без него список записей (`group_recordings` в
    /// `src-tauri/src/main.rs`) после чистки теряет длительность вместе с
    /// файлом, по размеру которого она сейчас считается.
    ///
    /// Дефолт — no-op, а не часть контракта `create`, намеренно: подставные
    /// фабрики в тестах `App` держат `root` как `PathBuf::from(".")` и на диск
    /// не пишут вовсе — содержательный дефолт тихо начал бы класть реальные
    /// файлы в рабочий каталог на каждом прогоне `cargo test`. Единственная
    /// содержательная реализация — `WavSinks`.
    ///
    /// `mic_muted_sec` — сколько секунд микрофон был выключен человеком (см.
    /// `App::set_mic_muted`); ноль — не выключался.
    ///
    /// `ended_ms` — когда запись закончилась, миллисекунды Unix-времени; ноль —
    /// не писать. По нему и длине WAV расшифровка находит, что в те же секунды
    /// показывал Google Meet (`meet_names.rs` в GUI). Конец, а не начало:
    /// при автозаписи файл начинается с кольцевого буфера, а не с момента
    /// детекта, и только «конец минус длина дорожки» даёт настоящее начало.
    fn write_meta(&self, _dir: &Path, _base: &str, _duration_sec: u32, _mic_muted_sec: u32, _ended_ms: i64) {}
}

/// Что оркестратору нужно от захвата: взять микрофон, отпустить микрофон,
/// забрать накопленное.
///
/// `open`/`close` — это ровно те две точки, где в Windows загорается и гаснет
/// индикатор микрофона, поэтому они и вынесены в трейт: privacy-инварианты
/// («мик берётся на детекте, а не в `App::new`», «отказ отпускает мик
/// немедленно») проверяются через `is_open`.
pub trait AudioIo {
    fn open(&mut self) -> Res;
    fn close(&mut self);
    /// Держим ли мы сейчас микрофон, то есть горит ли индикатор в Windows.
    ///
    /// Изначально существовал только ради тестов privacy-инвариантов — «мик
    /// берётся на детекте, а не в `App::new`» и «отказ отпускает мик
    /// немедленно» иначе не сформулировать вовсе. С появлением watchdog
    /// system-дорожки (`App::pump_audio`) зовётся и в рабочем коде: это тот
    /// же вопрос «идёт ли сейчас захват», который watchdog обязан задавать
    /// ДО того, как считать тишину подозрительной — в `Idle` пустая
    /// system-дорожка это норма, а не обрыв.
    fn is_open(&self) -> bool;
    /// Всё, что накопилось с прошлого раза: `(mic, system)`.
    fn drain(&mut self) -> (Vec<i16>, Vec<i16>);

    /// Запомнить выбор микрофона. Сам поток не трогает: к открытому захвату
    /// выбор применяет [`AudioIo::reopen_mic`], к закрытому — следующий `open()`.
    fn set_mic_device(&mut self, _choice: DeviceChoice) {}

    /// Пересобрать только поток микрофона под текущий выбор, не трогая
    /// системную дорожку, — смена микрофона посреди записи.
    ///
    /// Новый поток поднимается ДО того, как гасится старый: не открылся новый
    /// — старый пишет дальше, а ошибка уходит наверх. Звук старого потока,
    /// который успел натечь, не теряется — его отдаст следующий `drain()`
    /// раньше звука нового. Поэтому дорожка не рвётся и в файл не попадает
    /// дыра длиной в открытие устройства; на стыке остаётся только
    /// расхождение в одну-две пачки колбэка (единицы–десятки мс).
    ///
    /// Захват закрыт — делать нечего, `Ok`. Дефолт — no-op для фейков.
    fn reopen_mic(&mut self) -> Res {
        Ok(())
    }

    /// `Some(имя)` — при последнем `open()` просили это устройство, не нашли и
    /// взяли системный дефолт.
    fn fell_back_from(&self) -> Option<String> {
        None
    }

    /// Пересобрать loopback-захват, не трогая микрофон — ответ на watchdog
    /// молчащей system-дорожки (см. `App::pump_audio`).
    ///
    /// Дефолт — no-op: большинству фейков в тестах эта ветка не нужна, а там,
    /// где нужна (тест самого watchdog), фейк её переопределяет и считает
    /// вызовы. `CpalAudio` — единственная реализация, которой есть что
    /// пересобирать.
    ///
    /// На `has_system() == false` (см. ниже) watchdog не имеет права звать эту
    /// функцию вовсе — там дорожки нет легитимно, не по обрыву, пересборка
    /// звонила бы в пустоту каждые `SYS_WATCHDOG_TICKS`.
    fn reopen_loopback(&mut self) -> Res {
        Ok(())
    }

    /// Есть ли вообще вторая дорожка. `false` — системный звук захватить нечем,
    /// и запись обязана состоять из одного микрофона.
    ///
    /// Существует только ради macOS, где захват системного звука спрашивают у
    /// человека и он вправе отказать (см. `MacAudio::new_mic_only`). На Windows
    /// loopback-эндпоинт разрешения не требует, поэтому дефолт — `true`.
    ///
    /// Спрашивается в `open_sinks`, а не при записи: пустой `sys` из `drain`
    /// сам по себе неотличим от тишины, и без этого вопроса на диск ложился бы
    /// второй WAV, который открывается, играет тишину и выглядит как поломка
    /// записи, а не как отсутствие разрешения. Дорожки, которой нет, не должно
    /// быть и в файлах.
    ///
    /// Watchdog system-дорожки (`App::check_sys_watchdog`) тоже спрашивает
    /// именно это, а не только `is_open()` — по той же причине: без разрешения
    /// на macOS дорожки нет легитимно, и это не обрыв, который лечится
    /// переподключением.
    fn has_system(&self) -> bool {
        true
    }
}

impl Sink for WavSink {
    fn write(&mut self, samples: &[i16]) -> Res {
        WavSink::write(self, samples)?;
        Ok(())
    }

    fn finalize(self: Box<Self>) -> Res<PathBuf> {
        Ok(WavSink::finalize(*self)?)
    }
}

struct WavSinks;

impl SinkFactory for WavSinks {
    fn create(&self, dir: &Path, filename: &str) -> Res<Box<dyn Sink>> {
        Ok(Box::new(WavSink::create(dir, filename)?))
    }

    /// Формат зафиксирован намеренно узко — `{"v":1,"duration_sec":N}` плюс
    /// `"mic_muted_sec":M`, только если микрофон выключали: чем меньше здесь
    /// лежит, тем меньше поводов чинить формат потом. `v` держит место для
    /// будущей несовместимой правки, хотя сегодня не читается никем. Новое
    /// поле совместимо в обе стороны: старый читатель его не знает и
    /// пропускает, новый без него считает «не выключался».
    ///
    /// Ошибка записи не поднимается наружу и не должна портить исход
    /// `close_sinks`: файл-спутник вспомогательный, а не часть контракта
    /// «запись состоялась». Не записался — список записей продолжит считать
    /// длительность по размеру WAV, как до этой задачи.
    fn write_meta(&self, dir: &Path, base: &str, duration_sec: u32, mic_muted_sec: u32, ended_ms: i64) {
        let mut content = format!(r#"{{"v":1,"duration_sec":{duration_sec}"#);
        if mic_muted_sec > 0 {
            content.push_str(&format!(r#","mic_muted_sec":{mic_muted_sec}"#));
        }
        if ended_ms > 0 {
            content.push_str(&format!(r#","ended_ms":{ended_ms}"#));
        }
        content.push('}');
        if let Err(e) = std::fs::write(dir.join(format!("{base}.meta.json")), content) {
            log::warn!("не удалось записать {base}.meta.json: {e}");
        }
    }
}

/// Живут только пока идёт детект или запись. Drop останавливает захват,
/// поэтому индикатор микрофона в Windows гаснет сразу после Idle.
///
/// Windows-only вместе с `CpalAudio`, которая единственная её и строит:
/// у `MacAudio` системная дорожка не в потоке cpal, а в процесс-тапе
/// (`SystemTap`), и держать под неё поле здесь нечего.
#[cfg(target_os = "windows")]
struct Streams {
    /// Тихий render-поток: не даёт эндпоинту простаивать, иначе WASAPI loopback
    /// не отдаёт пакеты и дорожка `system` начинается не с открытия потока, а с
    /// момента, когда в системе впервые что-то заиграло (см. `start_silence`).
    ///
    /// Лежит здесь, а не рядом с `App`, ровно ради требования «живёт столько же,
    /// сколько захват»: раз он в той же структуре, что `_mic`/`_sys`, то один и
    /// тот же `open` его поднимает, а один и тот же Drop — гасит. Забыть погасить
    /// его отдельно невозможно, потому что отдельного гашения не существует.
    ///
    /// `Option`, потому что тишина — это средство выравнивания, а не условие
    /// записи (см. `open`).
    _silence: Option<cpal::Stream>,
    _mic: cpal::Stream,
    /// `None` — loopback-поток недоступен прямо сейчас: либо не поднялся при
    /// пересоздании в [`CpalAudio::reopen_loopback`], либо переподключение ещё
    /// не случилось. Запись при этом продолжается только микрофоном — ровно
    /// та же логика приоритета, что и у `_silence` выше: дорожка `system`
    /// дешевле потерять, чем всю встречу.
    _sys: Option<cpal::Stream>,
    rx_mic: Receiver<Vec<i16>>,
    rx_sys: Option<Receiver<Vec<i16>>>,
}

/// Реальный захват через cpal.
#[cfg(target_os = "windows")]
struct CpalAudio {
    streams: Option<Streams>,
    /// Какое устройство просить на следующем `open()`.
    mic: DeviceChoice,
    /// `Some(имя)` — на последнем `open()` просили не дефолт, не нашли и
    /// взяли системный дефолт.
    fell_back: Option<String>,
    /// `MR_DEBUG_TIMING=1` — замер стоимости открытия потоков и задержки
    /// первого чанка по каждой дорожке. Живого звонка отладчиком не поймать,
    /// а расхождение старта mic и loopback видно только на числах: это
    /// доказательная база для отдельной задачи про смещение дорожек.
    timing: bool,
    /// Начало `open()` — общая точка отсчёта для обеих дорожек.
    opened_at: Option<Instant>,
    logged_mic: bool,
    logged_sys: bool,
    /// Остаток звука старого микрофона после `reopen_mic` — уходит в начало
    /// следующего `drain()`.
    mic_carry: Vec<i16>,
}

#[cfg(target_os = "windows")]
impl CpalAudio {
    fn new(mic: DeviceChoice) -> Self {
        Self {
            streams: None,
            mic,
            fell_back: None,
            timing: std::env::var_os("MR_DEBUG_TIMING").is_some(),
            opened_at: None,
            logged_mic: false,
            logged_sys: false,
            mic_carry: Vec::new(),
        }
    }
}

#[cfg(target_os = "windows")]
impl AudioIo for CpalAudio {
    fn open(&mut self) -> Res {
        if self.streams.is_some() {
            return Ok(());
        }
        let (tx_mic, rx_mic) = channel();
        let (tx_sys, rx_sys) = channel();

        let t0 = Instant::now();
        // Тишина поднимается ПЕРВОЙ и намеренно: к моменту, когда откроется
        // loopback, эндпоинт уже обязан не простаивать. Открой мы её последней —
        // между стартом loopback и первым пакетом осталась бы дыра ровно той
        // длины, которую эта задача и убирает.
        //
        // Отказ тихого потока НЕ роняет запись: выравнивание — средство, а
        // встреча — цель, и «дорожки разъехались» несравнимо дешевле, чем «записи
        // нет вообще». Молчанием это не становится: причина уходит в лог, а
        // сам сценарий почти невозможен — устройство и конфиг здесь ровно те же,
        // что у loopback ниже, а output-поток вдобавок терпимее к формату
        // (AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM), так что упасть в одиночку ему
        // практически негде: почти всегда следом упадёт и `build_mic_capture`, уже с `?`.
        let _silence = match start_silence() {
            Ok(s) => Some(s),
            Err(e) => {
                log::warn!(
                    "не удалось поднять тихий render-поток: {e} — запись продолжится, но \
                     дорожка system может начаться позже mic (loopback молчит, пока эндпоинт \
                     простаивает) — выравнивание не гарантировано"
                );
                None
            }
        };
        let t1 = Instant::now();

        // Сначала ОТКРЫВАЕМ оба потока, не запуская ни одного. Открытие стоит
        // дорого и непредсказуемо (loopback на спящем BT-эндпоинте — до 795 мс
        // против 20 мс на проснувшемся), и вся эта разница ушла бы прямо в
        // расхождение дорожек, стартуй мы их по очереди «открыл-запустил».
        let (mic_pending, fell_back) = build_mic_capture(&self.mic, tx_mic)?;
        self.fell_back = fell_back;
        let t2 = Instant::now();
        let sys_pending = build_loopback_capture(tx_sys)?;
        let t3 = Instant::now();

        // ...и только теперь запускаем — двумя вызовами подряд, между которыми
        // не делается ничего. Отсюда и берётся остаточная Δ: это уже не
        // стоимость открытия, а только промежуток между двумя `Start()`.
        let _mic = mic_pending.play()?;
        let t4 = Instant::now();
        let _sys = sys_pending.play()?;
        let t5 = Instant::now();

        if self.timing {
            eprintln!(
                "[timing] start_silence           = {:?}{}",
                t1.duration_since(t0),
                if _silence.is_some() {
                    ""
                } else {
                    " (НЕ ПОДНЯЛСЯ)"
                }
            );
            eprintln!(
                "[timing] build(mic)              = {:?}",
                t2.duration_since(t1)
            );
            eprintln!(
                "[timing] build(loopback)         = {:?}",
                t3.duration_since(t2)
            );
            eprintln!(
                "[timing] play(mic)               = {:?}",
                t4.duration_since(t3)
            );
            eprintln!(
                "[timing] play(loopback)          = {:?}",
                t5.duration_since(t4)
            );
            // Остаточное смещение дорожек — промежуток между двумя стартами,
            // то есть ровно стоимость play(mic). Стоимость открытия сюда уже
            // не входит: она вся уплачена выше, до первого Start().
            eprintln!(
                "[timing] ожидаемая Δ дорожек     = {:?}",
                t4.duration_since(t3)
            );
            eprintln!(
                "[timing] open_streams всего      = {:?}",
                t5.duration_since(t0)
            );
        }
        self.opened_at = Some(t0);
        self.logged_mic = false;
        self.logged_sys = false;

        self.streams = Some(Streams {
            _silence,
            _mic,
            _sys: Some(_sys),
            rx_mic,
            rx_sys: Some(rx_sys),
        });
        Ok(())
    }

    /// Пересобирает loopback и тихий render-поток, не трогая микрофон.
    ///
    /// Вызывается по подозрению на мёртвый loopback (см. watchdog в
    /// `App::pump_audio`): и `_sys`, и `_silence` роняются здесь явно, ДО
    /// попытки поднять новые — иначе на Windows возможна кратковременная
    /// коллизия за один и тот же render-эндпоинт между старым потоком, который
    /// ещё не отпустил устройство, и новым, который его уже просит.
    ///
    /// Если пересборка падает — `_sys` остаётся `None`: запись не рвётся,
    /// продолжается одним микрофоном, а следующий тик watchdog попробует
    /// снова. Микрофон эта функция не видит и потому уронить не может — `_mic`
    /// вообще не участвует в пересборке.
    fn reopen_loopback(&mut self) -> Res {
        let Some(streams) = self.streams.as_mut() else {
            return Ok(());
        };
        streams._sys = None;
        streams._silence = None;
        streams.rx_sys = None;

        let (tx_sys, rx_sys) = channel();
        let silence = match start_silence() {
            Ok(s) => Some(s),
            Err(e) => {
                log::warn!("не удалось поднять тихий render-поток при переподключении: {e}");
                None
            }
        };
        // `?` здесь может вернуть раньше времени — `_sys`/`_silence`/`rx_sys`
        // уже сброшены в `None` строками выше, поэтому ранний выход оставляет
        // состояние ровно тем, каким его и должен видеть следующий тик
        // watchdog: loopback недоступен, микрофон не тронут.
        let sys_pending = build_loopback_capture(tx_sys)?;
        let sys = sys_pending.play()?;

        streams._silence = silence;
        streams._sys = Some(sys);
        streams.rx_sys = Some(rx_sys);
        Ok(())
    }

    /// Drop у cpal::Stream останавливает захват — этого достаточно.
    /// Тихий render-поток лежит в той же структуре и умирает тем же Drop'ом:
    /// отдельно его гасить не надо и, что важнее, невозможно забыть.
    fn close(&mut self) {
        self.streams = None;
        self.opened_at = None;
        self.mic_carry.clear();
    }

    /// См. докблок трейта. Loopback и тихий поток не трогаются вовсе.
    fn reopen_mic(&mut self) -> Res {
        let Some(streams) = self.streams.as_mut() else {
            return Ok(());
        };
        let (tx_mic, rx_mic) = channel();
        let (pending, fell_back) = build_mic_capture(&self.mic, tx_mic)?;
        let mic = pending.play()?;
        let old = std::mem::replace(&mut streams._mic, mic);
        let old_rx = std::mem::replace(&mut streams.rx_mic, rx_mic);
        drop(old);
        self.mic_carry.extend(old_rx.try_iter().flatten());
        self.fell_back = fell_back;
        Ok(())
    }

    fn is_open(&self) -> bool {
        self.streams.is_some()
    }

    fn drain(&mut self) -> (Vec<i16>, Vec<i16>) {
        let carry = std::mem::take(&mut self.mic_carry);
        let (mic, sys) = match &self.streams {
            Some(s) => (
                carry.into_iter().chain(s.rx_mic.try_iter().flatten()).collect::<Vec<i16>>(),
                // `None` — loopback сейчас не поднят (см. `reopen_loopback`):
                // тот же случай, что и полное молчание дорожки, для читателя
                // `drain()` неотличим и не обязан быть отличим — про причину
                // знает watchdog в `App::pump_audio`, а не эта функция.
                s.rx_sys
                    .as_ref()
                    .map(|rx| rx.try_iter().flatten().collect::<Vec<i16>>())
                    .unwrap_or_default(),
            ),
            None => (Vec::new(), Vec::new()),
        };
        if self.timing {
            // Замер грубый: drain зовётся из цикла раз в 200 мс, так что
            // «первый чанк» округлён вверх до тика. Для смещения масштаба
            // ~1 с этого хватает, для микросекундных выводов — нет.
            if let Some(t0) = self.opened_at {
                if !self.logged_mic && !mic.is_empty() {
                    eprintln!("[timing] первый чанк mic      = +{:?}", t0.elapsed());
                    self.logged_mic = true;
                }
                if !self.logged_sys && !sys.is_empty() {
                    eprintln!("[timing] первый чанк loopback = +{:?}", t0.elapsed());
                    self.logged_sys = true;
                }
            }
        }
        (mic, sys)
    }

    fn set_mic_device(&mut self, choice: DeviceChoice) {
        self.mic = choice;
    }

    fn fell_back_from(&self) -> Option<String> {
        self.fell_back.clone()
    }
}

/// Системная дорожка глазами `MacAudio`: «отдай накопленное». Поднимается
/// созданием, гаснет в Drop — отдельных start/stop у неё нет.
///
/// Трейт, а не голый `SystemTap`, ради тестов: жизненный цикл тапа по
/// переходам машины проверяется подставной дорожкой, без Core Audio и TCC.
#[cfg(target_os = "macos")]
pub trait SystemTrack {
    fn drain(&mut self) -> Vec<i16>;
}

#[cfg(target_os = "macos")]
impl SystemTrack for crate::capture::SystemTap {
    fn drain(&mut self) -> Vec<i16> {
        crate::capture::SystemTap::drain(self)
    }
}

/// Как поднять системную дорожку. `Err` — текст причины для лога.
#[cfg(target_os = "macos")]
type TapStarter = Box<dyn FnMut() -> Result<Box<dyn SystemTrack>, String>>;

/// Как открыть микрофон: живой поток (держим только ради его Drop) и имя
/// устройства, если просили другое и не нашли.
#[cfg(target_os = "macos")]
type MicOpener = Box<
    dyn FnMut(
        &DeviceChoice,
        std::sync::mpsc::Sender<Vec<i16>>,
    ) -> Res<(Box<dyn std::any::Any>, Option<String>)>,
>;

/// Реальный захват на macOS: микрофон через cpal, система — через процесс-тап.
///
/// Обе дорожки открываются в `open()` и гаснут в `close()`, как у
/// [`CpalAudio`] на Windows. Раньше тап поднимался на старте приложения и жил
/// весь процесс — ради уровня системного звука, которым достраивался детект.
/// Цена оказалась видимой: агрегат тапа открывает вход устройства вывода, и на
/// гарнитуре с микрофоном macOS весь день показывала оранжевый индикатор при
/// пустом приложении. Детект теперь смотрит на «чужой захват микрофона»
/// (`detector::macos`), и тапу незачем жить в простое.
///
/// `open()` зовут ровно три места ядра: `Action::StartRingBuffer` (взвод
/// «Записать встречу?» — отсюда предзапись системного звука),
/// `Action::StartFileWrite` (ручной старт) и `App::set_monitor(true)`
/// (проверка микрофона — полоска системного звука в ней живая, как и раньше).
/// `close()` — `DiscardRing`, `CloseFile`, `reset_to_idle`, выключение проверки.
///
/// `pub` — потому что `MacAudio::new` зовётся из `src-tauri/src/audio.rs`,
/// другого крейта. Поля при этом остаются приватными: наружу торчит только
/// конструктор.
#[cfg(target_os = "macos")]
pub struct MacAudio {
    mic: Option<Box<dyn std::any::Any>>,
    mic_rx: Option<Receiver<Vec<i16>>>,
    mic_choice: DeviceChoice,
    fell_back: Option<String>,
    open_mic: MicOpener,
    /// `None` — режим одного микрофона: человек отказал в разрешении на захват
    /// системного звука (см. `new_mic_only`).
    start_tap: Option<TapStarter>,
    /// Живая системная дорожка. `Some` только между `open()` и `close()`, и то
    /// если тап поднялся (см. `start_system`).
    system: Option<Box<dyn SystemTrack>>,
    /// `MR_DEBUG_TIMING=1` — то же, что у `CpalAudio`, и по той же причине:
    /// живого звонка отладчиком не поймать, а расхождение старта дорожек видно
    /// только на числах. На macOS здесь же видна цена старта тапа.
    timing: bool,
    /// Начало `open()` — общая точка отсчёта для обеих дорожек.
    opened_at: Option<Instant>,
    logged_mic: bool,
    logged_sys: bool,
    /// Остаток звука старого микрофона после `reopen_mic` — уходит в начало
    /// следующего `drain()`.
    mic_carry: Vec<i16>,
}

#[cfg(target_os = "macos")]
impl MacAudio {
    /// Обе дорожки. Тап здесь НЕ поднимается — только в `open()`.
    pub fn new(mic: DeviceChoice) -> Self {
        let start: TapStarter = Box::new(|| {
            crate::capture::SystemTap::start()
                .map(|t| Box::new(t) as Box<dyn SystemTrack>)
                .map_err(|e| e.to_string())
        });
        Self::with_parts(mic, cpal_mic_opener(), Some(start))
    }

    /// Без системной дорожки: пробный тап на старте не создался, потому что
    /// человек отказал в разрешении на захват звука.
    ///
    /// Отдельный конструктор, а не `new` с флагом, чтобы вызов читался как
    /// решение («пишем только микрофон»). Сказать об этом человеку обязан тот,
    /// кто сюда попал (`audio::run`), потому что отсюда до UI не дотянуться.
    pub fn new_mic_only(mic: DeviceChoice) -> Self {
        Self::with_parts(mic, cpal_mic_opener(), None)
    }

    fn with_parts(mic: DeviceChoice, open_mic: MicOpener, start_tap: Option<TapStarter>) -> Self {
        Self {
            mic: None,
            mic_rx: None,
            mic_choice: mic,
            fell_back: None,
            open_mic,
            start_tap,
            system: None,
            timing: std::env::var_os("MR_DEBUG_TIMING").is_some(),
            opened_at: None,
            logged_mic: false,
            logged_sys: false,
            mic_carry: Vec::new(),
        }
    }

    /// Поднять тап, если его ещё нет. Отказ не роняет `open()`: встреча с
    /// одним микрофоном дороже, чем никакая, — та же логика приоритета, что у
    /// `_sys` в `CpalAudio`. Дорожка при этом остаётся заявленной
    /// (`has_system`), так что watchdog заметит молчание и позовёт
    /// `reopen_loopback` — то есть ещё одну попытку.
    fn start_system(&mut self) {
        if self.system.is_some() {
            return;
        }
        let Some(start) = self.start_tap.as_mut() else {
            return;
        };
        let t0 = Instant::now();
        match start() {
            Ok(track) => {
                log::info!("системный тап поднят за {:?}", t0.elapsed());
                self.system = Some(track);
            }
            Err(e) => log::error!("системный тап не поднялся: {e} — пока пишется только микрофон"),
        }
    }
}

/// Настоящий микрофон через cpal.
#[cfg(target_os = "macos")]
fn cpal_mic_opener() -> MicOpener {
    Box::new(|choice, tx| {
        let (pending, fell_back) = build_mic_capture(choice, tx)?;
        let stream = pending.play()?;
        Ok((Box::new(stream) as Box<dyn std::any::Any>, fell_back))
    })
}

#[cfg(target_os = "macos")]
impl AudioIo for MacAudio {
    /// Тап первым, микрофон вторым. Создание агрегата посреди старта уже
    /// запущенного cpal-потока давало в нём overrun («A buffer underrun or
    /// overrun occurred») — порядок «тап, потом микрофон» этого не делает.
    ///
    /// Отказ микрофона — отказ всего `open()`, как и раньше: уже поднятый тап
    /// гасится следом, наполовину открытого захвата не остаётся. Отказ тапа —
    /// только минус системная дорожка (см. `start_system`).
    fn open(&mut self) -> Res {
        if self.mic.is_some() {
            return Ok(());
        }
        let t0 = Instant::now();
        self.start_system();
        let t1 = Instant::now();
        let (tx, rx) = channel();
        let (stream, fell_back) = match (self.open_mic)(&self.mic_choice, tx) {
            Ok(opened) => opened,
            Err(e) => {
                self.system = None;
                return Err(e);
            }
        };
        self.fell_back = fell_back;
        self.mic = Some(stream);
        self.mic_rx = Some(rx);
        let t2 = Instant::now();
        if self.timing {
            eprintln!("[timing] start(system tap)       = {:?}", t1 - t0);
            eprintln!("[timing] open(mic)               = {:?}", t2 - t1);
        }
        self.opened_at = Some(t0);
        self.logged_mic = false;
        self.logged_sys = false;
        Ok(())
    }

    /// Гасит обе дорожки. После этого наш процесс не держит ни одного входа —
    /// ни микрофона, ни агрегата тапа, — и индикаторы macOS гаснут.
    fn close(&mut self) {
        self.system = None;
        self.mic = None;
        self.mic_rx = None;
        self.opened_at = None;
        self.mic_carry.clear();
    }

    /// См. докблок трейта. Тап не трогается: системная дорожка идёт дальше.
    fn reopen_mic(&mut self) -> Res {
        if self.mic.is_none() {
            return Ok(());
        }
        let t0 = Instant::now();
        let (tx, rx) = channel();
        let (stream, fell_back) = (self.open_mic)(&self.mic_choice, tx)?;
        let old = self.mic.replace(stream);
        let old_rx = self.mic_rx.replace(rx);
        // Drop старого потока останавливает его колбэк; всё, что он успел
        // положить в канал, забирается после — ничего не теряется.
        drop(old);
        if let Some(rx) = old_rx {
            self.mic_carry.extend(rx.try_iter().flatten());
        }
        self.fell_back = fell_back;
        log::info!("микрофон сменён на лету за {:?}", t0.elapsed());
        Ok(())
    }

    /// Про микрофон — как и требует докблок трейта («горит ли индикатор»).
    /// Тап живёт ровно тогда же (поднимается и гаснет в тех же `open`/`close`).
    fn is_open(&self) -> bool {
        self.mic.is_some()
    }

    fn drain(&mut self) -> (Vec<i16>, Vec<i16>) {
        let mut mic = std::mem::take(&mut self.mic_carry);
        if let Some(rx) = self.mic_rx.as_ref() {
            mic.extend(rx.try_iter().flatten());
        }
        // Без тапа — пустой вектор, то есть ровно то же, что «тап есть, но
        // данных ещё нет». Разница между «дорожки нет вовсе» и «её сейчас нет»
        // видна не здесь, а в `has_system`.
        let sys = self
            .system
            .as_mut()
            .map(|t| t.drain())
            .unwrap_or_default();
        if self.timing {
            // Замер грубый: drain зовётся из цикла раз в 200 мс, так что
            // «первый чанк» округлён вверх до тика. Отсчёт — от начала open().
            if let Some(t0) = self.opened_at {
                if !self.logged_mic && !mic.is_empty() {
                    eprintln!("[timing] первый чанк mic      = +{:?}", t0.elapsed());
                    self.logged_mic = true;
                }
                if !self.logged_sys && !sys.is_empty() {
                    eprintln!("[timing] первый чанк system   = +{:?}", t0.elapsed());
                    self.logged_sys = true;
                }
            }
        }
        (mic, sys)
    }

    fn set_mic_device(&mut self, choice: DeviceChoice) {
        self.mic_choice = choice;
    }

    fn fell_back_from(&self) -> Option<String> {
        self.fell_back.clone()
    }

    /// Ответ на watchdog молчащей системной дорожки: пересобрать тап. Лечит
    /// и тап, не поднявшийся в `open()`, и агрегат, чьё устройство вывода
    /// пропало посреди записи (гарнитуру выдернули).
    fn reopen_loopback(&mut self) -> Res {
        if self.mic.is_none() {
            return Ok(());
        }
        self.system = None;
        self.start_system();
        if self.system.is_some() {
            Ok(())
        } else {
            Err("системный тап не поднялся".into())
        }
    }

    fn has_system(&self) -> bool {
        self.start_tap.is_some()
    }
}

/// Пиковый уровень по обеим дорожкам, 0..1.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Levels {
    pub mic: f32,
    pub system: f32,
}

/// Во сколько раз уровень падает за тик без сигнала. При тике 200 мс полоска
/// опускается примерно за полсекунды — глазу видно движение, но не мерцание.
const LEVEL_DECAY: f32 = 0.7;

fn peak(samples: &[i16]) -> f32 {
    samples
        .iter()
        .map(|s| (*s as f32 / i16::MAX as f32).abs())
        .fold(0.0, f32::max)
        // Масштаб — `i16::MAX`, а не `i16::MIN.abs()`, поэтому `i16::MIN` даёт
        // 1.0000305 — за пределами документированного диапазона `Levels`
        // (0..1). Раньше зажим стоял только в UI; контракт ядра обязан
        // держаться сам, а не полагаться на то, что его подстрахует другой слой.
        .min(1.0)
}

pub struct App {
    machine: SessionMachine,
    /// Корень записей. Конкретная папка считается из `started` — см. `month_dir`.
    root: PathBuf,
    ring_mic: RingBuffer,
    ring_sys: RingBuffer,
    sink_mic: Option<Box<dyn Sink>>,
    sink_sys: Option<Box<dyn Sink>>,
    audio: Box<dyn AudioIo>,
    sinks: Box<dyn SinkFactory>,
    current_source: String,
    started: DateTime<Local>,
    /// Включена ли явная проверка микрофона. Не состояние машины: она про
    /// запись, а это про «дай послушать».
    monitor: bool,
    /// Устройство сменили, пока шла запись, — она продолжает писаться прежним.
    ///
    /// Флаг нужен потому, что иначе смена микрофона во время записи выглядит
    /// выполненной: выпадашка показывает новое устройство, а дорожка пишется
    /// старым до конца встречи. Ровно этот молчаливый разрыв между «что
    /// показано» и «что происходит» однажды стоил сорока шести минут записи
    /// не тем микрофоном.
    mic_change_deferred: bool,
    /// Микрофон сменился на лету — интерфейсу пора сказать об этом. Снимается
    /// [`App::take_mic_switched`].
    mic_switched: bool,
    level_mic: f32,
    level_sys: f32,
    /// Сколько тиков подряд `drain()` отдавал пустую system-дорожку при
    /// открытых потоках. Считается только пока `audio.is_open()` — см.
    /// `check_sys_watchdog`.
    sys_silent_ticks: u32,
    /// То же для микрофона — см. `check_mic_watchdog`.
    mic_silent_ticks: u32,
    /// Сколько пустых тиков ждать до следующей попытки: растёт после каждой
    /// неудачной, сбрасывается живыми данными.
    mic_watchdog_wait: u32,
    /// Обрывы дорожек в записи — см. [`GapFill`].
    gap_mic: GapFill,
    gap_sys: GapFill,
    /// `Some((месячная папка, основа имени))` — прямо сейчас на диск пишется
    /// ровно эта пара дорожек. Ставится в `open_sinks`, сразу после подбора
    /// свободного имени, и снимается в `close_sinks` — то есть на любом уходе
    /// из записи, включая откат `reset_to_idle` после ошибки.
    ///
    /// Нужно затем, чтобы GUI (через `Status`, см. `src-tauri/src/status.rs`)
    /// мог отличить запись, которая ещё пишется, от уже готовой: список
    /// записей строится обходом каталога и не знает сам по себе, какой из
    /// найденных файлов ещё растёт, — а удалить растущий файл или начать его
    /// расшифровывать значило бы испортить идущую встречу.
    current_recording: Option<(String, String)>,
    /// Человек выключил микрофон посреди записи: на фоне шумно, а писать
    /// нужно только собеседников. В mic-дорожку вместо сэмплов идёт цифровая
    /// тишина ТОЙ ЖЕ длины — выбросить сэмплы было бы проще, но тогда
    /// mic-дорожка стала бы короче системной, и всё, что их сопоставляет
    /// (расшифровка с разметкой говорящих), разъехалось бы по времени.
    ///
    /// Поток микрофона при этом не закрывается: переоткрыть его на ходу —
    /// это пауза и риск не получить устройство обратно посреди встречи.
    ///
    /// Флаг живёт ровно одну запись: снимается на старте следующей (см.
    /// `open_sinks`) и на её конце. Перенесённый в новую встречу, он молча
    /// съел бы голос человека, который о выключении давно забыл.
    mic_muted: bool,
    /// Сколько сэмплов mic-дорожки этой записи заменено тишиной — для
    /// `mic_muted_sec` в файле-спутнике.
    mic_muted_samples: u64,
    /// Слушает выключенный микрофон: не заговорил ли человек, забыв о
    /// выключении (см. `muted_speech`). В файл из этого не идёт ничего.
    muted_speech: MutedSpeech,
    /// Детектор решил спросить «вы говорите?», а GUI ещё не забрал вопрос —
    /// см. `take_unmute_question`.
    unmute_question: bool,
}

impl App {
    /// Микрофон здесь НЕ открывается. Потоки поднимаются только по детекту,
    /// ручному старту или явной проверке — см. `Action::StartRingBuffer`.
    #[cfg(target_os = "windows")]
    pub fn new(root: PathBuf, mic: DeviceChoice) -> Self {
        Self::with_backends(root, Box::new(CpalAudio::new(mic)), Box::new(WavSinks))
    }

    /// Для платформ, где `AudioIo` собирается снаружи.
    ///
    /// На macOS это `MacAudio`: одним `DeviceChoice`, который принимает
    /// `App::new`, такой захват не описывается — снаружи решается, есть ли
    /// разрешение на системную дорожку (`MacAudio::new` или `new_mic_only`).
    ///
    /// `SinkFactory` при этом всегда `WavSinks`, как и в `App::new`:
    /// варьируется только `AudioIo`. Подставной `SinkFactory` остаётся делом
    /// тестов и `with_backends`.
    pub fn new_with_audio(root: PathBuf, audio: Box<dyn AudioIo>) -> Self {
        Self::with_backends(root, audio, Box::new(WavSinks))
    }

    /// Сменить микрофон.
    ///
    /// Захват открыт (идёт запись, предзапись или проверка) — поток микрофона
    /// пересобирается сразу ([`AudioIo::reopen_mic`]), и дорожка продолжается
    /// в тот же `.mic.wav` новым устройством. Захват закрыт — выбор ждёт
    /// следующего `open()`.
    ///
    /// Новое устройство не открылось — пишется прежнее, и это видно: флаг
    /// отложенности поднимается так же, как раньше при любой смене под
    /// записью. Иначе выпадашка показывала бы новое устройство, а дорожка
    /// писалась бы старым — ровно тот молчаливый разрыв, что однажды стоил
    /// сорока шести минут записи не тем микрофоном.
    pub fn set_mic_device(&mut self, choice: DeviceChoice) {
        self.audio.set_mic_device(choice);
        let busy = !matches!(self.machine.state(), State::Idle);
        if !self.audio.is_open() {
            self.mic_change_deferred = busy;
            return;
        }
        match self.audio.reopen_mic() {
            Ok(()) => {
                self.mic_change_deferred = false;
                self.mic_switched = true;
            }
            Err(e) => {
                log::error!("микрофон на лету не сменился: {e} — пишется прежний");
                self.mic_change_deferred = busy;
            }
        }
    }

    /// `true` один раз после каждой удачной смены микрофона на лету.
    pub fn take_mic_switched(&mut self) -> bool {
        std::mem::take(&mut self.mic_switched)
    }

    /// `true` — выбранное устройство ждёт следующей записи, текущая идёт на
    /// прежнем.
    pub fn mic_change_deferred(&self) -> bool {
        self.mic_change_deferred
    }

    /// `Some(имя)` — писали не тем микрофоном, о котором просили.
    pub fn device_warning(&self) -> Option<String> {
        self.audio.fell_back_from()
    }

    /// `Some((папка, основа))` — сейчас на диск пишется ровно эта запись.
    /// `None` — не пишем ничего (Idle, Armed, или проверка микрофона: у неё
    /// синков вовсе нет).
    pub fn current_recording(&self) -> Option<(String, String)> {
        self.current_recording.clone()
    }

    pub fn levels(&self) -> Levels {
        Levels {
            mic: self.level_mic,
            system: self.level_sys,
        }
    }

    pub fn is_monitoring(&self) -> bool {
        self.monitor
    }

    /// Выключить или включить микрофон в идущей записи. `false` — команда не
    /// применена: записи нет.
    ///
    /// Только в `Recording`. До записи выключать нечего, а запомненный заранее
    /// флаг сработал бы во встрече, о которой человек ещё не думал. В `Armed`
    /// тоже нет: кольцо предзаписи уже набрано с голосом, и «выключить» там
    /// значило бы обещать то, чего первые 30 секунд файла не выполнят.
    pub fn set_mic_muted(&mut self, on: bool) -> bool {
        if !matches!(self.machine.state(), State::Recording(_)) {
            return false;
        }
        if self.mic_muted != on {
            self.muted_speech.reset();
            self.unmute_question = false;
        }
        self.mic_muted = on;
        true
    }

    pub fn is_mic_muted(&self) -> bool {
        self.mic_muted
    }

    /// Забрать вопрос «вы говорите при выключенном микрофоне?», если детектор
    /// его задал. Один раз: следующий `true` будет только после паузы детектора.
    pub fn take_unmute_question(&mut self) -> bool {
        std::mem::take(&mut self.unmute_question) && self.mic_muted
    }

    /// Человек ответил «нет, я не вам» — не спрашивать подольше
    /// (`muted_speech::SNOOZE`).
    pub fn decline_unmute_question(&mut self) {
        self.muted_speech.snooze(crate::muted_speech::SNOOZE);
    }

    /// То, что уходит в mic-дорожку: сами сэмплы или, при выключенном
    /// микрофоне, тишина той же длины (почему той же — см. поле `mic_muted`).
    fn mic_to_write(&mut self, mic: Vec<i16>) -> Vec<i16> {
        if !self.mic_muted {
            return mic;
        }
        if self.muted_speech.feed(&mic) {
            self.unmute_question = true;
        }
        self.mic_muted_samples += mic.len() as u64;
        vec![0; mic.len()]
    }

    /// Явная проверка микрофона: открыть потоки, ничего не записывая.
    ///
    /// Инвариант «микрофон открыт только когда мы слушаем» сохраняется по
    /// смыслу: слушаем именно потому, что попросили. Индикатор Windows при этом
    /// честно горит.
    ///
    /// Выключение гасит потоки ТОЛЬКО в `Idle`. Если за время проверки пришёл
    /// детект, потоки уже принадлежат записи — закрыть их здесь значило бы
    /// оборвать встречу тем, что пользователь выключил проверку.
    pub fn set_monitor(&mut self, on: bool) -> Res {
        if !matches!(self.machine.state(), State::Idle) {
            self.monitor = on;
            return Ok(());
        }
        // `self.monitor` встаёт ТОЛЬКО после успешного `open()`. Отказ `open()`
        // (устройство занято или исчезло) не имеет права оставить включённым
        // флаг при закрытых потоках: иначе в том же тике в окно уйдёт
        // `{mic: 0, system: 0, monitoring: true}` — кнопка «Остановить
        // проверку», полоски на нуле, неотличимо от «микрофон не слышит»,
        // ровно то, от чего обещает защищать докблок `drain_ctl`. Ложное
        // состояние держалось бы до следующего клика или автовыключения через
        // 60 секунд. Для ветки выключения порядок не важен — `close()` не падает.
        if on {
            self.audio.open()?;
            self.monitor = true;
        } else {
            self.audio.close();
            self.level_mic = 0.0;
            self.level_sys = 0.0;
            self.monitor = false;
        }
        Ok(())
    }

    fn with_backends(root: PathBuf, audio: Box<dyn AudioIo>, sinks: Box<dyn SinkFactory>) -> Self {
        Self {
            machine: SessionMachine::new(),
            root,
            ring_mic: RingBuffer::new(RING_CAPACITY),
            ring_sys: RingBuffer::new(RING_CAPACITY),
            sink_mic: None,
            sink_sys: None,
            audio,
            sinks,
            current_source: "manual".into(),
            started: Local::now(),
            monitor: false,
            mic_change_deferred: false,
            mic_switched: false,
            level_mic: 0.0,
            level_sys: 0.0,
            sys_silent_ticks: 0,
            mic_silent_ticks: 0,
            mic_watchdog_wait: MIC_WATCHDOG_TICKS,
            gap_mic: GapFill::default(),
            gap_sys: GapFill::default(),
            current_recording: None,
            mic_muted: false,
            mic_muted_samples: 0,
            muted_speech: MutedSpeech::default(),
            unmute_question: false,
        }
    }

    pub fn state(&self) -> State {
        self.machine.state()
    }

    pub fn state_is_armed(&self) -> bool {
        matches!(self.machine.state(), State::Armed)
    }

    /// Забрать всё, что накопилось в каналах захвата.
    fn drain_channels(&mut self) -> (Vec<i16>, Vec<i16>) {
        self.audio.drain()
    }

    /// Выбросить всё, что уже лежит в каналах захвата, — «запись начинается
    /// отсюда».
    ///
    /// # Зачем
    ///
    /// `pump_audio` дренирует каналы РАНЬШЕ, чем смотрит на состояние машины, и
    /// пишет всё, что вынул, если состояние — `Recording`. На тике, где случился
    /// переход `Idle → Recording`, «всё, что вынул» — это ещё и звук, пришедший
    /// ДО нажатия: до тика проходит до 200 мс, и если до старта шла проверка
    /// микрофона, каналы к этому моменту уже полны.
    ///
    /// Ловится это только на живой машине: ручная проверка Task 4 дала
    /// системную дорожку на 5119 сэмплов (0.32 с) длиннее микрофонной при
    /// одновременном закрытии обеих. Часть той разницы — вот эта.
    ///
    /// Две беды сразу, и вторая хуже первой:
    ///
    /// 1. **Расхождение дорожек.** Раздельные дорожки существуют, чтобы их можно
    ///    было сопоставлять; лишние 200 мс в начале одной из них это ломают.
    /// 2. **Звук до согласия.** В файл попадает то, что звучало до того, как
    ///    человек решил записывать. Для системной дорожки это нарушение
    ///    обещания дизайн-дока; для микрофонной (когда до старта была включена
    ///    проверка микрофона, и канал уже полон) — это ещё и запись голоса,
    ///    которую никто не просил.
    ///
    /// # Почему только на ручном старте
    ///
    /// Это `Action::StartFileWrite`, то есть `Idle → Recording` — единственный
    /// путь, где запись начинается «с этого мгновения». Путь автодетекта идёт
    /// через `Armed`, где предзапись — сознательная фича: кольцо копит 30 с
    /// именно затем, чтобы в файл попало то, что было ДО ответа. Там
    /// выбрасывать нечего и незачем, и `Action::FlushRingToFile` эта правка не
    /// трогает вовсе.
    fn discard_pending_audio(&mut self) {
        let _ = self.drain_channels();
    }

    /// Событие → переход машины → применение действия.
    ///
    /// # Почему ошибка применения сбрасывает машину
    ///
    /// Машина переходит ДО того, как действие применено (иначе не узнать, какое
    /// действие применять), поэтому провалившееся действие оставляет состояние
    /// и реальный мир в разных точках. Самый дорогой случай: `FlushRingToFile`
    /// не смог открыть файлы — машина уже в `Recording(Auto)`, `sink_*` пусты,
    /// потоки открыты. Дальше `pump_audio` через `if let Some(w)` молча ничего
    /// не пишет и возвращает `Ok`, а `close_sinks` с двумя `None` возвращает
    /// `Ok` без единого файла: **отказ выглядит как успех**. В Task 6 это
    /// маскировал `?` в `main` (процесс просто падал), но в Task 7 GUI ловит
    /// ошибку и живёт дальше — получился бы живой интерфейс с горящим
    /// индикатором мика, который не пишет ничего.
    ///
    /// Выбран сброс в `Idle`, а не откат состояния назад, по двум причинам.
    /// Во-первых, `Idle` — единственная точка, где у КАЖДОГО поля есть
    /// известное значение (нет синков, нет потоков, кольцо пусто), поэтому
    /// «мир сошёлся с машиной» здесь проверяется, а не выводится рассуждением;
    /// откат же в `Armed` пришлось бы дополнять разбором того, что именно
    /// действие успело сделать до падения (открыть потоки? слить кольцо?).
    /// Во-вторых, `Idle` честнее по смыслу: запись не начата и микрофон
    /// отпущен — ровно это и произошло. Откат в `Armed` оставил бы горящий
    /// индикатор и крутящееся кольцо после того, как запись уже провалилась.
    ///
    /// Ошибка при этом не глотается — она уходит наверх, к тому, кто умеет о
    /// ней сказать (в Task 7 — GUI).
    pub fn on_event(&mut self, e: Event, source: Option<&MicSession>) -> Res {
        if let Some(s) = source {
            self.current_source = s.process_name.clone();
        }
        let action = self.machine.handle(e);
        match self.apply(action) {
            Ok(()) => Ok(()),
            Err(err) => {
                self.reset_to_idle();
                Err(err)
            }
        }
    }

    /// Свести машину и мир в одну точку после провалившегося действия.
    ///
    /// Машина пересоздаётся, а не «переводится» в `Idle`: легального события
    /// «у меня всё сломалось» в `enum Event` нет, а `session.rs` — готовый
    /// модуль, трогать его нельзя. `SessionMachine::new()` — это и есть Idle.
    ///
    /// `close_sinks` зовётся best-effort: его собственная ошибка отбрасывается,
    /// потому что наверх уже уходит первая, настоящая причина. Но позвать его
    /// надо обязательно — если синки успели открыться и в них что-то попало,
    /// это «что-то» лучше дописать и финализировать, чем бросить недописанным.
    fn reset_to_idle(&mut self) {
        let _ = self.close_sinks();
        self.audio.close();
        self.monitor = false;
        self.mic_change_deferred = false;
        self.ring_mic.drain_to_vec();
        self.ring_sys.drain_to_vec();
        self.machine = SessionMachine::new();
    }

    fn apply(&mut self, action: Action) -> Res {
        match action {
            Action::StartRingBuffer => {
                self.started = Local::now();
                // Микрофон берётся ИМЕННО ЗДЕСЬ — на детекте, до вопроса.
                // Индикатор мика в Windows загорается в этот момент.
                self.audio.open()?;
            }
            Action::DiscardRing => {
                self.ring_mic.drain_to_vec();
                self.ring_sys.drain_to_vec();
                self.audio.close(); // отказ — отпускаем микрофон немедленно
                self.monitor = false;
                // Записи, которая шла бы на прежнем устройстве, больше нет.
                self.mic_change_deferred = false;
            }
            Action::StartFileWrite => {
                self.started = Local::now();
                self.current_source = "manual".into();
                self.audio.open()?;
                // ...и сразу выбрасываем всё, что уже лежит в каналах: это звук
                // ДО нажатия «записать». См. докблок `discard_pending_audio` —
                // без этой строки первый же `pump_audio` дописал бы его в начало
                // файла.
                //
                // Именно ЗДЕСЬ, между `open()` и `open_sinks()`, а не после:
                // так выброшено ровно предзаписное, а всё, что натечёт за время
                // создания файлов (миллисекунды), уже относится к записи и
                // сохраняется.
                self.discard_pending_audio();
                self.open_sinks()?;
            }
            Action::FlushRingToFile => {
                // Начало записи — первый звук в файле, то есть начало кольца, а
                // не момент вопроса: ответить могут и через час, и через четыре
                // (`started` выставлен ещё на взводе). От `started` считаются имя
                // файла и длительность в `.meta.json`.
                let кольцо = self.ring_mic.len().max(self.ring_sys.len()) as i64;
                self.started =
                    Local::now() - chrono::Duration::milliseconds(кольцо * 1000 / SAMPLE_RATE as i64);
                self.open_sinks()?;
                let mut mic = self.ring_mic.drain_to_vec();
                let mut sys = self.ring_sys.drain_to_vec();
                // Оба кольца кончаются «сейчас»; короткое (поток молчал)
                // дополняется тишиной спереди, чтобы дорожки начались вместе.
                let длина = mic.len().max(sys.len());
                for кольцо in [&mut mic, &mut sys] {
                    if кольцо.len() < длина {
                        кольцо.splice(0..0, std::iter::repeat(0).take(длина - кольцо.len()));
                    }
                }
                if let Some(w) = self.sink_mic.as_mut() {
                    w.write(&mic)?;
                }
                if let Some(w) = self.sink_sys.as_mut() {
                    w.write(&sys)?;
                }
            }
            Action::CloseFile => {
                let result = self.close_sinks();
                self.audio.close();
                self.monitor = false;
                // Следующая запись возьмёт уже новое устройство — откладывать
                // больше нечего.
                self.mic_change_deferred = false;
                // FinalizeDone обязан уйти в машину ДАЖЕ при ошибке закрытия.
                // Иначе она навсегда останется в Finalizing, откуда единственный
                // выход — это событие, и приложение молча перестанет записывать
                // что-либо вообще. В Task 7 (аудио-цикл в фоновом потоке под Tauri)
                // это будет выглядеть как живой GUI, который ничего не пишет.
                //
                // `reset_to_idle` в on_event сегодня подстраховал бы и этот
                // случай, но полагаться на страховку тут нельзя: докблок
                // `State::Finalizing` требует присылать FinalizeDone ВСЕГДА,
                // включая провал закрытия, — это контракт машины, а не
                // внутреннее дело `apply`. Уважать его дешевле здесь, чем
                // чинить снаружи пересозданием машины.
                self.machine.handle(Event::FinalizeDone);
                result?;
            }
            Action::None => {}
        }
        Ok(())
    }

    /// Открывает обе дорожки под одним, гарантированно свободным именем.
    fn open_sinks(&mut self) -> Res {
        // Отсчёт обрывов — с начала файла (см. `GapFill`).
        let now = Instant::now();
        self.gap_mic.start(now);
        self.gap_sys.start(now);
        // Каждая запись начинается с включённым микрофоном — см. поле `mic_muted`.
        self.mic_muted = false;
        self.mic_muted_samples = 0;
        self.unmute_question = false;
        let src = self.current_source.clone();
        let dir = month_dir(&self.root, self.started);
        let (mic, sys) = free_name_pair(&dir, self.started, &src)?;
        // Ставится ДО попытки создать файлы, а не после успеха: даже если
        // вторая дорожка не откроется и `open_sinks` вернёт `Err`, `on_event`
        // позовёт `reset_to_idle` → `close_sinks`, который снимает это поле
        // безусловно (см. его докблок) — так что лишняя запись здесь не
        // протекает, а более раннее выставление не оставляет окна, в котором
        // файл mic уже существует на диске, а `current_recording` ещё `None`.
        let folder = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let base = mic.strip_suffix(".mic.wav").unwrap_or(&mic).to_string();
        self.current_recording = Some((folder, base));
        // Порядок важен: если вторая дорожка не открылась, первую надо закрыть,
        // иначе на диске останется осиротевший mic-файл.
        let sink_mic = self.sinks.create(&dir, &mic)?;
        // Дорожки, которую нечем наполнить, на диске быть не должно — см.
        // докблок `AudioIo::has_system`. Имя `sys` при этом всё равно выбрано
        // выше и не пропадает: `free_name_pair` считает пару занятой, если
        // занято ЛЮБОЕ из двух имён, так что следующая запись — хоть с
        // разрешением, хоть без — на это имя уже не сядет.
        if !self.audio.has_system() {
            self.sink_mic = Some(sink_mic);
            self.sink_sys = None;
            return Ok(());
        }
        match self.sinks.create(&dir, &sys) {
            Ok(sink_sys) => {
                self.sink_mic = Some(sink_mic);
                self.sink_sys = Some(sink_sys);
                Ok(())
            }
            Err(e) => {
                let _ = sink_mic.finalize();
                let _ = std::fs::remove_file(dir.join(&mic));
                Err(e)
            }
        }
    }

    /// Дописывает хвост и финализирует обе дорожки.
    ///
    /// Ошибку дописывания запоминаем, но НЕ выходим по `?`: финализировать
    /// файл надо в любом случае. hound пишет длину данных в заголовок только
    /// на finalize(); без него на диске останется WAV, который существует,
    /// весит сотни мегабайт, открывается плеером — и играет тишину.
    /// Отказ здесь выглядит как успех, поэтому дорожка финализируется даже
    /// тогда, когда запись хвоста в неё провалилась.
    fn close_sinks(&mut self) -> Res {
        // Снимается здесь безусловно, до самой попытки дописать и
        // финализировать: этот метод — единственный выход из «сейчас
        // пишется» что по обычному стопу (`Action::CloseFile`), что по
        // откату после ошибки (`reset_to_idle`), и в обоих случаях запись
        // либо уже закончена, либо вот-вот будет брошена — «идёт прямо
        // сейчас» в любом из этих исходов уже неправда.
        //
        // Значение при этом не выбрасывается, а забирается в `recording`:
        // ниже оно нужно, чтобы подписать файл-спутник с длительностью тем
        // же именем, что и сами дорожки.
        let recording = self.current_recording.take();
        // Хвост, натёкший между последним pump_audio и стопом.
        let (mic, sys) = self.drain_channels();
        let mic = self.mic_to_write(mic);
        // Дорожка, которая молчала до самого стопа, дописывается тишиной до
        // конца записи — иначе она короче второй (см. `GapFill`).
        let now = Instant::now();
        let mut mic = with_gap(&mut self.gap_mic, mic, now);
        let mut sys = with_gap(&mut self.gap_sys, sys, now);
        mic.resize(mic.len() + self.gap_mic.tail(now), 0);
        sys.resize(sys.len() + self.gap_sys.tail(now), 0);
        self.gap_mic.stop();
        self.gap_sys.stop();
        let mut first_err: Option<Box<dyn std::error::Error>> = None;

        if let Some(w) = self.sink_mic.as_mut() {
            if let Err(e) = w.write(&mic) {
                first_err.get_or_insert(e);
            }
        }
        if let Some(w) = self.sink_sys.as_mut() {
            if let Err(e) = w.write(&sys) {
                first_err.get_or_insert(e);
            }
        }
        let mut any_finalized = false;
        for sink in [self.sink_mic.take(), self.sink_sys.take()]
            .into_iter()
            .flatten()
        {
            match sink.finalize() {
                Ok(p) => {
                    println!("записано: {}", p.display());
                    any_finalized = true;
                }
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }

        // Файл-спутник пишется только если на диске реально осталась хотя бы
        // одна дорожка. Без этого гейта на откате после ошибки, где
        // `open_sinks` уже успел удалить единственный созданный mic-файл
        // (см. его докблок), появился бы `.meta.json`-сирота без единого WAV
        // рядом — то есть запись, которой не существует, с длительностью.
        if any_finalized {
            if let Some((_, base)) = &recording {
                let dir = month_dir(&self.root, self.started);
                let duration = elapsed_seconds(self.started, Local::now());
                let muted = muted_seconds(self.mic_muted_samples);
                self.sinks.write_meta(&dir, base, duration, muted, Local::now().timestamp_millis());
            }
        }
        self.mic_muted = false;
        self.mic_muted_samples = 0;
        self.unmute_question = false;

        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Прокачать накопленные семплы туда, куда велит текущее состояние.
    pub fn pump_audio(&mut self) -> Res {
        let (mic, sys) = self.drain_channels();
        self.check_sys_watchdog(&sys);
        self.check_mic_watchdog(&mic);
        // Уровень считается всегда, когда что-то течёт: в записи он даровой
        // (данные и так проходят здесь), в проверке — единственный смысл.
        // Затухание, а не мгновенный ноль: иначе полоска мигала бы на паузах
        // между словами.
        //
        // Уровень mic — по настоящим сэмплам и при выключенном микрофоне: на
        // macOS этим числом гейтится конец встречи (`Detect::step` в GUI), а
        // выключение микрофона в записи не значит, что встреча кончилась.
        // Пустую полоску выключенного микрофона рисует окно, а не ядро.
        self.level_mic = peak(&mic).max(self.level_mic * LEVEL_DECAY);
        self.level_sys = peak(&sys).max(self.level_sys * LEVEL_DECAY);
        match self.machine.state() {
            State::Armed => {
                self.ring_mic.push_slice(&mic);
                self.ring_sys.push_slice(&sys);
            }
            State::Recording(_) => {
                let mic = self.mic_to_write(mic);
                let now = Instant::now();
                let (mic, sys) = (with_gap(&mut self.gap_mic, mic, now), with_gap(&mut self.gap_sys, sys, now));
                if let Some(w) = self.sink_mic.as_mut() {
                    w.write(&mic)?;
                }
                if let Some(w) = self.sink_sys.as_mut() {
                    w.write(&sys)?;
                }
            }
            // Idle и Finalizing: сэмплы дренированы и отброшены. В проверке
            // это и требуется — послушать, ничего не сохранив.
            _ => {}
        }
        Ok(())
    }

    /// Считает подряд идущие пустые тики system-дорожки и переподключает
    /// loopback, когда их набирается [`SYS_WATCHDOG_TICKS`].
    ///
    /// Гейт по `is_open()` обязателен: в `Idle` без `monitor` пустая
    /// system-дорожка — не сигнал обрыва, а единственно возможное состояние
    /// (потоков попросту нет). Без гейта счётчик набирал бы порог в первые же
    /// секунды после каждого штатного `close()` и слал бы `reopen_loopback`
    /// в пустоту.
    ///
    /// Гейт по `has_system()` обязателен по той же причине, но для macOS:
    /// после отказа в разрешении на захват звука (`MacAudio` без тапа)
    /// system-дорожки нет легитимно, не по обрыву — без этого гейта watchdog
    /// каждые `SYS_WATCHDOG_TICKS` звонил бы в `reopen_loopback` тому, у кого
    /// пересобирать нечего, и заваливал бы лог одной и той же бесполезной
    /// ошибкой на весь звонок.
    ///
    /// Переподключение здесь не считается ошибкой самого `pump_audio` и не
    /// уходит по `?` — та же логика приоритета, что у `_silence` и `_sys` в
    /// `CpalAudio`: пропавшая system-дорожка дешевле, чем остановленная
    /// запись. Обе ветки исхода видны только через лог.
    fn check_sys_watchdog(&mut self, sys: &[i16]) {
        if !self.audio.is_open() || !self.audio.has_system() {
            self.sys_silent_ticks = 0;
            return;
        }
        if !sys.is_empty() {
            self.sys_silent_ticks = 0;
            return;
        }
        self.sys_silent_ticks += 1;
        if self.sys_silent_ticks < SYS_WATCHDOG_TICKS {
            return;
        }
        self.sys_silent_ticks = 0;
        log::error!(
            "system-дорожка молчит {SYS_WATCHDOG_TICKS} тиков подряд — переподключаю loopback"
        );
        match self.audio.reopen_loopback() {
            Ok(()) => log::warn!("loopback-поток переподключён"),
            Err(e) => log::error!("переподключить loopback не удалось: {e}"),
        }
    }

    /// Микрофон, открытый, но не присылающий ни сэмпла, открывается заново —
    /// как system-дорожка в [`Self::check_sys_watchdog`]. Звук за время обрыва
    /// не теряет синхронность второй дорожки: обрыв заполняется тишиной
    /// (`GapFill`).
    ///
    /// Ошибка переоткрытия не останавливает запись: system-дорожка идёт дальше,
    /// а следующая попытка — через удвоенное ожидание.
    fn check_mic_watchdog(&mut self, mic: &[i16]) {
        if !self.audio.is_open() || !mic.is_empty() {
            self.mic_silent_ticks = 0;
            self.mic_watchdog_wait = MIC_WATCHDOG_TICKS;
            return;
        }
        self.mic_silent_ticks += 1;
        if self.mic_silent_ticks < self.mic_watchdog_wait {
            return;
        }
        self.mic_silent_ticks = 0;
        log::error!(
            "микрофон молчит {} тиков подряд — открываю его заново",
            self.mic_watchdog_wait
        );
        self.mic_watchdog_wait = (self.mic_watchdog_wait * 2).min(MIC_WATCHDOG_MAX_TICKS);
        if let Err(e) = self.audio.reopen_mic() {
            log::error!("заново открыть микрофон не удалось: {e}");
        }
    }
}

/// Пакет дорожки с тишиной на месте обрыва перед ним (см. [`GapFill`]).
fn with_gap(gap: &mut GapFill, chunk: Vec<i16>, now: Instant) -> Vec<i16> {
    let zeros = gap.before(chunk.len(), now);
    if zeros == 0 {
        return chunk;
    }
    let mut out = vec![0; zeros];
    out.extend(chunk);
    out
}

/// Первая mic-сессия, которая не наша собственная.
///
/// Мы сами держим микрофон всё время, пока живы Armed и Recording (его берут на
/// детекте, до вопроса), и детектор честно возвращает нас в списке — он сообщает
/// факт «процесс держит мик», а не мнение о том, звонок это или нет. Отфильтровать
/// себя — обязанность потребителя, иначе собственный захват маскирует уход
/// настоящей сессии, и `SessionGone` не приходит НИКОГДА:
///
///  * в `Armed` — вопрос висит вечно, кольцо крутится, индикатор мика горит,
///    хотя встреча давно кончилась (сломан инвариант «сессия исчезла до ответа →
///    кольцо выброшено, микрофон отпущен»);
///  * в `Recording(Auto)` — запись не останавливается по концу звонка вообще,
///    только руками (сломано правило «Recording{Auto} — стоп по SessionGone»).
///
/// Ни детектор, ни захват поодиночке этой ошибки иметь не могут — она живёт ровно
/// в шве между ними, то есть появляется впервые там, где оба модуля впервые
/// оказались в одном процессе.
fn first_foreign_session(sessions: Vec<MicSession>, me: u32) -> Option<MicSession> {
    sessions.into_iter().find(|s| s.pid != me)
}

/// Решение по одному опросу детектора: кто теперь активная сессия и какое
/// событие из этого следует.
///
/// Живёт здесь, а не в `main.rs`, потому что потребителей ядра теперь двое —
/// консоль и Tauri-оболочка, — и фильтр своего pid обязателен обоим одинаково.
/// Оставь его в бинаре, и GUI пришлось бы написать эту логику заново; ошибись
/// он в ней — приложение детектило бы само себя, `SessionGone` не приходил бы
/// никогда, а тесты консоли остались бы зелёными.
///
/// Вынесено из цикла намеренно. Фикс само-детекта — это ДВЕ вещи: сама
/// `first_foreign_session` и то, что её результат заведён в `was_active`,
/// откуда и берутся `SessionAppeared`/`SessionGone`. Хелпер был покрыт
/// тестами, проводка — нет, а бага жила именно в проводке. Пока эта строка
/// стояла в `main`, её можно было откатить на `.next()`, и все тесты
/// остались бы зелёными.
///
/// `was_active` передаётся, а не хранится: функция чистая — тот же вход даёт
/// тот же выход, и оба перехода (появление/уход) проверяются без цикла,
/// детектора и WASAPI.
pub fn poll_to_event(
    was_active: bool,
    sessions: Vec<MicSession>,
    me: u32,
) -> (Option<MicSession>, Option<Event>) {
    let active = first_foreign_session(sessions, me);
    let event = match (active.is_some(), was_active) {
        (true, false) => Some(Event::SessionAppeared),
        (false, true) => Some(Event::SessionGone),
        // Состояние не изменилось: повторный детект той же встречи — шум,
        // а повторное «сессий по-прежнему нет» — тем более.
        _ => None,
    };
    (active, event)
}

/// Вставляет порядковый номер в имя записи: `..._zoom.mic.wav` → `..._zoom_2.mic.wav`.
///
/// Опирается ровно на один инвариант `recording_filename`: первая точка в имени
/// отделяет основу от `{дорожка}.wav`. Он выполняется по построению — источник
/// проходит через `sanitize_source`, которая заменяет всё неалфавитно-цифровое
/// на `-`, а дата/время состоят из цифр, `-` и `_`. Формат даты здесь не
/// дублируется: имя берётся у `storage` и правится, а не собирается заново.
///
/// Разделитель — `_`, а не `-`, именно потому, что `sanitize_source` не может
/// его выпустить: `zoom_2` однозначно читается как «источник zoom, запись №2»,
/// тогда как `zoom-2` конфликтовал бы с процессом, который сам зовётся «Zoom 2».
/// Секунды между стартом записи и моментом её закрытия — длительность,
/// которую `close_sinks` кладёт в файл-спутник (см. `SinkFactory::write_meta`).
///
/// Не пересчёт по размеру файла, а то, что `App` и так знает — `self.started`
/// против «сейчас»: вторая оценка была бы избыточной и в теории могла бы
/// разойтись с первой на округлении хвостовых миллисекунд записи в WAV.
///
/// `saturating` в оба конца: перевод часов назад посреди записи — редкость,
/// но не должен ни запаниковать, ни дать отрицательную длительность, а
/// встреча длиной в `u32::MAX` секунд (136 лет) не то, ради чего стоит
/// возвращать `Result`.
fn elapsed_seconds(started: DateTime<Local>, now: DateTime<Local>) -> u32 {
    now.signed_duration_since(started)
        .num_seconds()
        .max(0)
        .try_into()
        .unwrap_or(u32::MAX)
}

/// Сэмплы тишины выключенного микрофона → секунды для файла-спутника.
///
/// Вверх, а не вниз: по этому числу список решает, была ли тишина в
/// mic-дорожке намеренной (см. `quiet_mic` в GUI), и выключение на полсекунды
/// не имеет права превратиться в «не выключался».
fn muted_seconds(samples: u64) -> u32 {
    samples
        .div_ceil(SAMPLE_RATE as u64)
        .try_into()
        .unwrap_or(u32::MAX)
}

fn with_seq(base: &str, n: u32) -> String {
    match base.split_once('.') {
        Some((stem, rest)) => format!("{stem}_{n}.{rest}"),
        None => format!("{base}_{n}"),
    }
}

/// Подбирает имена обеих дорожек так, чтобы ни одно не затёрло существующий файл.
///
/// Проблема: имя содержит время с точностью до минуты, а `hound` открывает файл
/// через `File::create`, который truncate'ит молча. Две записи в одну минуту
/// (вышел из звонка и сразу зашёл обратно; `x` и тут же `s`) затирали друг друга
/// без единого сообщения — тихая потеря записи.
///
/// Решение — суффикс-счётчик, общий для обеих дорожек. Именно общий: mic и system
/// одной записи обязаны лежать под одним именем, иначе их не сопоставить, поэтому
/// номер принимается только когда СВОБОДНЫ ОБА кандидата. Отсюда же и место фикса —
/// здесь, где обе дорожки открываются вместе, а не внутри `recording_filename`,
/// которая про вторую дорожку ничего не знает.
///
/// Первая запись в минуту сохраняет имя ровно по спеке (`..._zoom.mic.wav`) —
/// суффикс появляется только начиная со второй, так что обычный случай не меняется.
///
/// Проверка «файла нет» и его создание не атомарны, но это не гонка на практике:
/// приложение однопоточно по части открытия файлов и рассчитано на один экземпляр.
/// Два одновременно запущенных экземпляра дрались бы за микрофон куда заметнее,
/// чем за имя файла.
fn free_name_pair(dir: &Path, started: DateTime<Local>, source: &str) -> Res<(String, String)> {
    let mic = recording_filename(started, source, Track::Mic);
    let sys = recording_filename(started, source, Track::System);
    if !dir.join(&mic).exists() && !dir.join(&sys).exists() {
        return Ok((mic, sys));
    }
    for n in 2..=MAX_SEQ {
        let (m, s) = (with_seq(&mic, n), with_seq(&sys, n));
        if !dir.join(&m).exists() && !dir.join(&s).exists() {
            return Ok((m, s));
        }
    }
    Err(Box::new(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!(
            "не удалось подобрать свободное имя для записи «{mic}» в {}: \
             занято больше {MAX_SEQ} вариантов",
            dir.display()
        ),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Trigger;
    use chrono::TimeZone;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn момент() -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 7, 17, 14, 30, 0).unwrap()
    }

    /// Уникальный временный каталог, удаляется в Drop. Тот же приём, что в
    /// `storage::tests`: без внешних зависимостей и без мусора в `%TEMP%`.
    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path =
                std::env::temp_dir().join(format!("meeting-recorder-app-{tag}-{pid}-{nanos}-{n}"));
            std::fs::create_dir_all(&path).expect("создать временный каталог");
            Self(path)
        }
    }

    impl std::ops::Deref for ScratchDir {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn коснуться(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), b"").expect("создать файл-заглушку");
    }

    fn сессия(pid: u32, name: &str) -> MicSession {
        MicSession {
            pid,
            process_name: name.into(),
        }
    }

    // ---- фильтр своего pid --------------------------------------------------

    /// Регресс на реальную багу, найденную при сборке целого: пока мы держим
    /// микрофон (Armed/Recording), детектор возвращает нас самих, и без фильтра
    /// уход настоящей сессии становится невидимым — `SessionGone` не приходит.
    #[test]
    fn собственная_сессия_не_считается_встречей() {
        let sessions = vec![сессия(42, "meeting-recorder.exe")];
        assert_eq!(first_foreign_session(sessions, 42), None);
    }

    #[test]
    fn чужая_сессия_находится_даже_если_наша_идёт_первой() {
        let sessions = vec![сессия(42, "meeting-recorder.exe"), сессия(7, "Zoom.exe")];
        assert_eq!(
            first_foreign_session(sessions, 42),
            Some(сессия(7, "Zoom.exe"))
        );
    }

    #[test]
    fn пустой_список_даёт_none() {
        assert_eq!(first_foreign_session(Vec::new(), 42), None);
    }

    #[test]
    fn единственная_чужая_сессия_возвращается_как_есть() {
        let sessions = vec![сессия(7, "Zoom.exe")];
        assert_eq!(
            first_foreign_session(sessions, 42),
            Some(сессия(7, "Zoom.exe"))
        );
    }

    // ---- проводка фикса: poll_to_event ------------------------------------
    //
    // Тесты выше проверяют хелпер, эти — то, что его результат действительно
    // заведён в решение о событии. Мутация «вернуть `.next()` вместо фильтра»
    // (в любом из двух мест — в самой `first_foreign_session` или в вызове из
    // `poll_to_event`) валит именно эту группу.

    /// Гвоздь всей баги. Мы в Armed/Recording, то есть сами держим микрофон и
    /// сами же попадаем в список детектора. Zoom вышел из звонка — остались
    /// только мы. Это обязано читаться как «сессий нет» → `SessionGone`.
    ///
    /// Без фильтра своего pid `active` был бы `Some(мы)`, `is_active` осталось
    /// бы `true` при `was_active == true`, и события не случилось бы ВООБЩЕ:
    /// в Armed вопрос висел бы вечно с горящим микрофоном, в Recording(Auto)
    /// запись не остановилась бы по концу звонка никогда.
    #[test]
    fn уход_zoom_даёт_session_gone_даже_пока_мы_держим_микрофон() {
        let (active, event) = poll_to_event(true, vec![сессия(42, "meeting-recorder.exe")], 42);
        assert_eq!(active, None, "наш собственный захват — не встреча");
        assert_eq!(
            event,
            Some(Event::SessionGone),
            "уход настоящей сессии обязан быть виден, даже когда мик держим мы"
        );
    }

    /// Обратная сторона того же шва: собственный захват не имеет права
    /// выглядеть началом встречи — иначе приложение предложило бы записать
    /// само себя, а на `y` ушло бы в самоподдерживающийся детект.
    #[test]
    fn собственный_захват_не_поднимает_session_appeared() {
        let (active, event) = poll_to_event(false, vec![сессия(42, "meeting-recorder.exe")], 42);
        assert_eq!(active, None);
        assert_eq!(event, None, "мы сами себе не встреча");
    }

    /// Чужая сессия рядом с нашей — всё ещё встреча: фильтр обязан убирать
    /// ровно нас, а не всё подряд.
    #[test]
    fn zoom_рядом_с_нашей_сессией_остаётся_активной_встречей() {
        let (active, event) = poll_to_event(
            true,
            vec![сессия(42, "meeting-recorder.exe"), сессия(7, "Zoom.exe")],
            42,
        );
        assert_eq!(active, Some(сессия(7, "Zoom.exe")));
        assert_eq!(event, None, "встреча уже шла — повторного события не нужно");
    }

    #[test]
    fn появление_zoom_из_тишины_даёт_session_appeared() {
        let (active, event) = poll_to_event(false, vec![сессия(7, "Zoom.exe")], 42);
        assert_eq!(active, Some(сессия(7, "Zoom.exe")));
        assert_eq!(event, Some(Event::SessionAppeared));
    }

    #[test]
    fn исчезновение_последней_сессии_даёт_session_gone() {
        let (active, event) = poll_to_event(true, Vec::new(), 42);
        assert_eq!(active, None);
        assert_eq!(event, Some(Event::SessionGone));
    }

    /// Тишина в Idle — самый частый опрос, событий быть не должно.
    #[test]
    fn пустой_опрос_без_активной_сессии_не_даёт_события() {
        let (active, event) = poll_to_event(false, Vec::new(), 42);
        assert_eq!(active, None);
        assert_eq!(event, None);
    }

    // ---- подставной бэкенд -------------------------------------------------
    //
    // Всё, что ниже, существует ради веток ошибок. Живой cpal и живой hound
    // по команде не падают, поэтому инварианты «финализируем обе дорожки даже
    // при ошибке записи», «FinalizeDone уходит даже при провале закрытия» и
    // «микрофон отпущен» без фейков не выполняются в тестах ни разу.

    /// Общий журнал вызовов: он же способ увидеть, что именно App сделал с
    /// дорожками и микрофоном. Rc/RefCell, а не каналы — App однопоточен,
    /// а `cpal::Stream` и так `!Send`.
    type Журнал = Rc<RefCell<Vec<String>>>;

    fn журнал() -> Журнал {
        Rc::new(RefCell::new(Vec::new()))
    }

    fn ошибка(текст: &str) -> Box<dyn std::error::Error> {
        Box::new(std::io::Error::other(текст.to_string()))
    }

    /// Что именно должно сломаться в подставных дорожках.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Поломка {
        Нет,
        /// `create` не открывает дорожку вовсе — сценарий «диск полон».
        НеОткрывается,
        /// `write` падает только у mic — так проверяется, что беда с одной
        /// дорожкой не уносит финализацию второй.
        ХвостMicНеПишется,
        /// `finalize` падает у обеих.
        НеФинализируется,
    }

    struct ФейкSink {
        дорожка: &'static str,
        журнал: Журнал,
        падать_на_write: bool,
        падать_на_finalize: bool,
    }

    impl Sink for ФейкSink {
        fn write(&mut self, samples: &[i16]) -> Res {
            if self.падать_на_write {
                self.журнал
                    .borrow_mut()
                    .push(format!("write-err:{}", self.дорожка));
                return Err(ошибка("запись сэмплов провалилась"));
            }
            // Цифровая тишина помечается отдельно: так видно, что выключенный
            // микрофон пишет нули, а не выбрасывает сэмплы. Звук в остальных
            // тестах ненулевой, их записи этот хвост не трогает.
            let тишина = if !samples.is_empty() && samples.iter().all(|s| *s == 0) {
                ":тишина"
            } else {
                ""
            };
            self.журнал
                .borrow_mut()
                .push(format!("write:{}:{}{тишина}", self.дорожка, samples.len()));
            Ok(())
        }

        fn finalize(self: Box<Self>) -> Res<PathBuf> {
            // Пишем в журнал ДО проверки поломки: нам важен сам факт попытки
            // финализации, а не её успех.
            self.журнал
                .borrow_mut()
                .push(format!("finalize:{}", self.дорожка));
            if self.падать_на_finalize {
                return Err(ошибка("финализация провалилась"));
            }
            Ok(PathBuf::from(format!("{}.wav", self.дорожка)))
        }
    }

    struct ФейкSinks {
        журнал: Журнал,
        поломка: Поломка,
    }

    impl SinkFactory for ФейкSinks {
        fn create(&self, _dir: &Path, filename: &str) -> Res<Box<dyn Sink>> {
            // Дорожку опознаём по имени — App открывает их одним и тем же
            // вызовом, и другого способа их различить у фабрики нет.
            let mic = filename.contains(".mic.");
            let дорожка = if mic { "mic" } else { "system" };
            if self.поломка == Поломка::НеОткрывается {
                self.журнал
                    .borrow_mut()
                    .push(format!("create-err:{дорожка}"));
                return Err(ошибка("не удалось открыть дорожку"));
            }
            self.журнал.borrow_mut().push(format!("create:{дорожка}"));
            Ok(Box::new(ФейкSink {
                дорожка,
                журнал: self.журнал.clone(),
                падать_на_write: self.поломка
                    == Поломка::ХвостMicНеПишется
                    && mic,
                падать_на_finalize: self.поломка
                    == Поломка::НеФинализируется,
            }))
        }

        /// Реального файла не пишет — только фиксирует вызов в журнале, тем же
        /// приёмом, что и `create`/`Sink::write`, чтобы тесты `App` проверяли
        /// факт и содержимое вызова, не трогая диск.
        fn write_meta(&self, _dir: &Path, base: &str, duration_sec: u32, mic_muted_sec: u32, _ended_ms: i64) {
            self.журнал
                .borrow_mut()
                .push(format!("meta:{base}:{duration_sec}"));
            // Отдельной строкой, а не хвостом к `meta:` — разбор той строки в
            // тестах длительности остаётся прежним.
            if mic_muted_sec > 0 {
                self.журнал
                    .borrow_mut()
                    .push(format!("meta-muted:{mic_muted_sec}"));
            }
        }
    }

    struct ФейкAudio {
        журнал: Журнал,
        открыт: bool,
        /// Что отдавать по каждому вызову drain, по порядку.
        очередь: Vec<(Vec<i16>, Vec<i16>)>,
        /// Куда фейк кладёт последний выбор устройства — тест смотрит сюда.
        выбор: Rc<RefCell<Option<DeviceChoice>>>,
        /// Что вернуть из `fell_back_from`: `Some` — притворяемся, что просили
        /// это устройство и не нашли.
        подмена: Option<String>,
        /// `true` — `reopen_loopback` отвечает ошибкой, как настоящий
        /// `CpalAudio`, когда пересобрать loopback не удалось.
        reopen_падает: bool,
        /// `true` — `reopen_mic` отказывает: новое устройство не открылось.
        reopen_mic_падает: bool,
        /// `false` — притворяемся `MacAudio` без тапа: человек отказал в
        /// разрешении на захват системного звука.
        есть_система: bool,
    }

    impl AudioIo for ФейкAudio {
        fn open(&mut self) -> Res {
            self.открыт = true;
            self.журнал.borrow_mut().push("audio:open".into());
            Ok(())
        }

        fn close(&mut self) {
            if self.открыт {
                self.журнал.borrow_mut().push("audio:close".into());
            }
            self.открыт = false;
        }

        fn is_open(&self) -> bool {
            self.открыт
        }

        fn drain(&mut self) -> (Vec<i16>, Vec<i16>) {
            // Закрытый захват не отдаёт ничего — как и настоящий.
            if !self.открыт || self.очередь.is_empty() {
                return (Vec::new(), Vec::new());
            }
            self.очередь.remove(0)
        }

        fn set_mic_device(&mut self, choice: DeviceChoice) {
            *self.выбор.borrow_mut() = Some(choice);
        }

        fn fell_back_from(&self) -> Option<String> {
            self.подмена.clone()
        }

        fn reopen_mic(&mut self) -> Res {
            self.журнал.borrow_mut().push("audio:reopen_mic".into());
            if self.reopen_mic_падает {
                return Err(ошибка("микрофон не открылся"));
            }
            Ok(())
        }

        fn reopen_loopback(&mut self) -> Res {
            self.журнал.borrow_mut().push("audio:reopen_loopback".into());
            if self.reopen_падает {
                return Err(ошибка("loopback не поднялся"));
            }
            Ok(())
        }

        fn has_system(&self) -> bool {
            self.есть_система
        }
    }

    /// Захват, который всегда отказывает на `open()` — «устройство занято
    /// другим приложением». Используется и в тестах на Armed (провал детекта),
    /// и в тестах на `set_monitor` (провал проверки): оба инварианта ловятся
    /// одним и тем же отказом, второго фейка заводить незачем.
    struct МикЗанят;
    impl AudioIo for МикЗанят {
        fn open(&mut self) -> Res {
            Err(ошибка("микрофон занят другим приложением"))
        }
        fn close(&mut self) {}
        fn is_open(&self) -> bool {
            false
        }
        fn drain(&mut self) -> (Vec<i16>, Vec<i16>) {
            (Vec::new(), Vec::new())
        }
    }

    // ---- MacAudio: системный тап живёт только пока открыт захват ----------
    //
    // Регресс оранжевого индикатора: тап (и его агрегат, открывающий вход
    // гарнитуры) раньше жил весь процесс. Теперь он обязан подниматься на тех
    // же переходах машины, что и микрофон, и гаснуть вместе с ним. Микрофон и
    // тап здесь подставные: журнал пишет, кто когда поднялся и погас (гашение
    // — из Drop, то есть ровно тогда, когда отпустил бы настоящий).

    #[cfg(target_os = "macos")]
    struct ФейкТап(Журнал);

    #[cfg(target_os = "macos")]
    impl SystemTrack for ФейкТап {
        fn drain(&mut self) -> Vec<i16> {
            vec![7; 4]
        }
    }

    #[cfg(target_os = "macos")]
    impl Drop for ФейкТап {
        fn drop(&mut self) {
            self.0.borrow_mut().push("tap:stop".into());
        }
    }

    #[cfg(target_os = "macos")]
    struct ФейкМик(Журнал);

    #[cfg(target_os = "macos")]
    impl Drop for ФейкМик {
        fn drop(&mut self) {
            self.0.borrow_mut().push("mic:close".into());
        }
    }

    /// `тап_поднимается: false` — тап отказывает (устройство вывода пропало).
    /// `с_тапом: false` — режим одного микрофона (`MacAudio::new_mic_only`).
    #[cfg(target_os = "macos")]
    fn mac_audio(ж: &Журнал, с_тапом: bool, тап_поднимается: bool) -> MacAudio {
        let жм = ж.clone();
        let open_mic: MicOpener = Box::new(move |_choice, _tx| {
            жм.borrow_mut().push("mic:open".into());
            Ok((Box::new(ФейкМик(жм.clone())) as Box<dyn std::any::Any>, None))
        });
        let жт = ж.clone();
        let start: TapStarter = Box::new(move || {
            if !тап_поднимается {
                жт.borrow_mut().push("tap:fail".into());
                return Err("устройство вывода пропало".into());
            }
            жт.borrow_mut().push("tap:start".into());
            Ok(Box::new(ФейкТап(жт.clone())) as Box<dyn SystemTrack>)
        });
        MacAudio::with_parts(DeviceChoice::Default, open_mic, с_тапом.then_some(start))
    }

    /// Смена микрофона на лету: новый поток открывается до закрытия старого,
    /// тап не трогается, а звук старого потока идёт в дорожку раньше нового.
    #[cfg(target_os = "macos")]
    #[test]
    fn смена_микрофона_не_трогает_тап_и_не_теряет_хвост() {
        let ж = журнал();
        let жм = ж.clone();
        let n = Rc::new(RefCell::new(0i16));
        let open_mic: MicOpener = Box::new(move |_choice, tx| {
            *n.borrow_mut() += 1;
            let k = *n.borrow();
            жм.borrow_mut().push(format!("mic:open{k}"));
            // Поток сразу «наговорил» — по значению видно, чей это звук.
            tx.send(vec![k; 3]).unwrap();
            Ok((Box::new(ФейкМик(жм.clone())) as Box<dyn std::any::Any>, None))
        });
        let жт = ж.clone();
        let start: TapStarter = Box::new(move || {
            жт.borrow_mut().push("tap:start".into());
            Ok(Box::new(ФейкТап(жт.clone())) as Box<dyn SystemTrack>)
        });
        let mut audio = MacAudio::with_parts(DeviceChoice::Default, open_mic, Some(start));
        audio.open().expect("open");
        audio.set_mic_device(DeviceChoice::Id("usb".into()));
        audio.reopen_mic().expect("смена");
        assert_eq!(захват(&ж), ["tap:start", "mic:open1", "mic:open2", "mic:close"]);
        let (mic, _) = audio.drain();
        assert_eq!(mic, vec![1, 1, 1, 2, 2, 2], "сначала хвост старого микрофона, потом новый");
        assert!(audio.is_open());
    }

    /// Новый микрофон не открылся — старый пишет дальше.
    #[cfg(target_os = "macos")]
    #[test]
    fn отказ_нового_микрофона_оставляет_старый() {
        let ж = журнал();
        let жм = ж.clone();
        let раз = Rc::new(RefCell::new(0));
        let open_mic: MicOpener = Box::new(move |_choice, _tx| {
            *раз.borrow_mut() += 1;
            if *раз.borrow() > 1 {
                return Err(ошибка("устройство пропало"));
            }
            жм.borrow_mut().push("mic:open".into());
            Ok((Box::new(ФейкМик(жм.clone())) as Box<dyn std::any::Any>, None))
        });
        let mut audio = MacAudio::with_parts(DeviceChoice::Default, open_mic, None);
        audio.open().expect("open");
        assert!(audio.reopen_mic().is_err());
        assert_eq!(захват(&ж), ["mic:open"], "старый поток не закрыт");
        assert!(audio.is_open());
    }

    #[cfg(target_os = "macos")]
    fn mac_стенд(ж: &Журнал, поломка: Поломка, тап_поднимается: bool) -> App {
        App::with_backends(
            PathBuf::from("."),
            Box::new(mac_audio(ж, true, тап_поднимается)),
            Box::new(ФейкSinks {
                журнал: ж.clone(),
                поломка,
            }),
        )
    }

    /// Только записи захвата — без файловых событий фейковых синков.
    #[cfg(target_os = "macos")]
    fn захват(ж: &Журнал) -> Vec<String> {
        ж.borrow()
            .iter()
            .filter(|s| s.starts_with("tap:") || s.starts_with("mic:"))
            .cloned()
            .collect()
    }

    #[cfg(target_os = "macos")]
    fn zoom() -> MicSession {
        MicSession {
            pid: 7,
            process_name: "zoom.us".into(),
        }
    }

    /// Гвоздь задачи: в простое ни тапа, ни микрофона — ни в `App::new`, ни
    /// на прокачке, сколько бы тиков ни прошло.
    #[cfg(target_os = "macos")]
    #[test]
    fn простой_не_поднимает_тап() {
        let ж = журнал();
        let mut app = mac_стенд(&ж, Поломка::Нет, true);
        for _ in 0..50 {
            app.pump_audio().unwrap();
        }
        assert!(захват(&ж).is_empty(), "в Idle захвата быть не должно: {:?}", захват(&ж));
    }

    /// Взвод «Записать встречу?» поднимает тап, отказ гасит его вместе с
    /// микрофоном.
    #[cfg(target_os = "macos")]
    #[test]
    fn взвод_поднимает_тап_а_отказ_гасит() {
        let ж = журнал();
        let mut app = mac_стенд(&ж, Поломка::Нет, true);
        app.on_event(Event::SessionAppeared, Some(&zoom())).unwrap();
        assert_eq!(захват(&ж), ["tap:start", "mic:open"]);
        app.on_event(Event::UserDeclined, None).unwrap();
        assert_eq!(захват(&ж), ["tap:start", "mic:open", "tap:stop", "mic:close"]);
    }

    /// Встреча кончилась до ответа (`DiscardRing` по `SessionGone`) — тап
    /// гаснет так же, как на отказе.
    #[cfg(target_os = "macos")]
    #[test]
    fn конец_встречи_до_ответа_гасит_тап() {
        let ж = журнал();
        let mut app = mac_стенд(&ж, Поломка::Нет, true);
        app.on_event(Event::SessionAppeared, Some(&zoom())).unwrap();
        app.on_event(Event::SessionGone, None).unwrap();
        assert_eq!(захват(&ж).last().map(String::as_str), Some("mic:close"));
        assert!(захват(&ж).contains(&"tap:stop".to_string()));
    }

    /// Предзапись обязана содержать системный звук с первых тиков взвода:
    /// тап поднимается на `StartRingBuffer`, до вопроса, а не на ответе.
    #[cfg(target_os = "macos")]
    #[test]
    fn предзапись_в_armed_содержит_системный_звук() {
        let ж = журнал();
        let mut app = mac_стенд(&ж, Поломка::Нет, true);
        app.on_event(Event::SessionAppeared, Some(&zoom())).unwrap();
        app.pump_audio().unwrap();
        assert_eq!(app.ring_sys.drain_to_vec(), vec![7; 4]);
    }

    /// Ручной старт поднимает тап, стоп гасит.
    #[cfg(target_os = "macos")]
    #[test]
    fn ручной_старт_поднимает_тап_а_стоп_гасит() {
        let ж = журнал();
        let mut app = mac_стенд(&ж, Поломка::Нет, true);
        app.on_event(Event::ManualStart, None).unwrap();
        assert_eq!(захват(&ж), ["tap:start", "mic:open"]);
        app.on_event(Event::ManualStop, None).unwrap();
        assert_eq!(захват(&ж), ["tap:start", "mic:open", "tap:stop", "mic:close"]);
    }

    /// Провал действия сбрасывает машину (`reset_to_idle`) — и тап вместе с ней.
    #[cfg(target_os = "macos")]
    #[test]
    fn откат_после_ошибки_гасит_тап() {
        let ж = журнал();
        let mut app = mac_стенд(&ж, Поломка::НеОткрывается, true);
        assert!(app.on_event(Event::ManualStart, None).is_err());
        assert_eq!(app.state(), State::Idle);
        assert_eq!(захват(&ж), ["tap:start", "mic:open", "tap:stop", "mic:close"]);
    }

    /// Проверка микрофона ведёт себя как раньше: полоска системного звука в
    /// ней живая, значит тап поднимается, и гаснет с выключением проверки.
    #[cfg(target_os = "macos")]
    #[test]
    fn проверка_микрофона_поднимает_и_гасит_тап() {
        let ж = журнал();
        let mut app = mac_стенд(&ж, Поломка::Нет, true);
        app.set_monitor(true).unwrap();
        assert_eq!(захват(&ж), ["tap:start", "mic:open"]);
        app.set_monitor(false).unwrap();
        assert_eq!(захват(&ж), ["tap:start", "mic:open", "tap:stop", "mic:close"]);
    }

    /// Тап не поднялся на старте записи — запись идёт микрофоном, а watchdog
    /// молчащей дорожки пробует поднять тап ещё раз.
    #[cfg(target_os = "macos")]
    #[test]
    fn тап_не_поднялся_запись_идёт_а_watchdog_пробует_снова() {
        let ж = журнал();
        let mut app = mac_стенд(&ж, Поломка::Нет, false);
        app.on_event(Event::ManualStart, None).unwrap();
        assert!(matches!(app.state(), State::Recording(_)));
        for _ in 0..SYS_WATCHDOG_TICKS {
            app.pump_audio().unwrap();
        }
        // Фейковый микрофон здесь тоже не присылает ни сэмпла, поэтому на том
        // же тике его открывает заново и свой watchdog (`MIC_WATCHDOG_TICKS`):
        // новый поток открывается раньше, чем закрывается старый.
        assert_eq!(захват(&ж), ["tap:fail", "mic:open", "tap:fail", "mic:open", "mic:close"]);
    }

    /// Микрофон не открылся — уже поднятый тап обязан погаснуть: наполовину
    /// открытый захват держал бы агрегат (и вход гарнитуры) без записи.
    #[cfg(target_os = "macos")]
    #[test]
    fn отказ_микрофона_гасит_уже_поднятый_тап() {
        let ж = журнал();
        let жт = ж.clone();
        let start: TapStarter = Box::new(move || {
            жт.borrow_mut().push("tap:start".into());
            Ok(Box::new(ФейкТап(жт.clone())) as Box<dyn SystemTrack>)
        });
        let open_mic: MicOpener = Box::new(|_choice, _tx| Err(ошибка("микрофон занят")));
        let mut audio = MacAudio::with_parts(DeviceChoice::Default, open_mic, Some(start));
        assert!(audio.open().is_err());
        assert!(!audio.is_open());
        assert_eq!(захват(&ж), ["tap:start", "tap:stop"]);
    }

    /// Режим одного микрофона тап не трогает вовсе.
    #[cfg(target_os = "macos")]
    #[test]
    fn режим_одного_микрофона_тап_не_поднимает() {
        let ж = журнал();
        let mut audio = mac_audio(&ж, false, true);
        audio.open().unwrap();
        assert!(!audio.has_system());
        audio.close();
        assert_eq!(захват(&ж), ["mic:open", "mic:close"]);
    }

    /// App на подставном бэкенде. `dir` — заведомо несуществующий путь: до
    /// файловой системы эти тесты не доходят, всё ловится фейками.
    fn стенд(
        журнал: &Журнал, поломка: Поломка, звук: Vec<(Vec<i16>, Vec<i16>)>
    ) -> App {
        стенд_с_системой(журнал, поломка, звук, true)
    }

    /// `есть_система: false` — захват без системной дорожки, то есть `MacAudio`
    /// после отказа в разрешении на захват звука.
    fn стенд_с_системой(
        журнал: &Журнал,
        поломка: Поломка,
        звук: Vec<(Vec<i16>, Vec<i16>)>,
        есть_система: bool,
    ) -> App {
        App::with_backends(
            PathBuf::from("."),
            Box::new(ФейкAudio {
                журнал: журнал.clone(),
                открыт: false,
                очередь: звук,
                выбор: Rc::new(RefCell::new(None)),
                подмена: None,
                reopen_падает: false,
                reopen_mic_падает: false,
                есть_система,
            }),
            Box::new(ФейкSinks {
                журнал: журнал.clone(),
                поломка,
            }),
        )
    }

    /// Стенд, у которого захват можно расспросить про устройство: возвращает
    /// App и общую ссылку на то, что фейку сказали выбрать.
    fn стенд_с_устройством(
        журнал: &Журнал,
        подмена: Option<&str>,
    ) -> (App, Rc<RefCell<Option<DeviceChoice>>>) {
        let выбор = Rc::new(RefCell::new(None));
        let app = App::with_backends(
            PathBuf::from("."),
            Box::new(ФейкAudio {
                журнал: журнал.clone(),
                открыт: false,
                очередь: Vec::new(),
                выбор: выбор.clone(),
                подмена: подмена.map(str::to_string),
                reopen_падает: false,
                reopen_mic_падает: false,
                есть_система: true,
            }),
            Box::new(ФейкSinks {
                журнал: журнал.clone(),
                поломка: Поломка::Нет,
            }),
        );
        (app, выбор)
    }

    /// Стенд для watchdog system-дорожки: та же форма, что `стенд`, но
    /// `звук` — не одноразовый список, а то, что `drain()` отдаёт на КАЖДОМ
    /// тике (watchdog-тестам нужны десятки одинаковых тиков подряд, и
    /// плодить их вручную было бы шумом, а не сигналом).
    fn стенд_watchdog(
        журнал: &Журнал,
        тик: (Vec<i16>, Vec<i16>),
        reopen_падает: bool,
        тиков: usize,
    ) -> App {
        App::with_backends(
            PathBuf::from("."),
            Box::new(ФейкAudio {
                журнал: журнал.clone(),
                открыт: false,
                очередь: std::iter::repeat(тик).take(тиков).collect(),
                выбор: Rc::new(RefCell::new(None)),
                подмена: None,
                reopen_падает,
                reopen_mic_падает: false,
                есть_система: true,
            }),
            Box::new(ФейкSinks {
                журнал: журнал.clone(),
                поломка: Поломка::Нет,
            }),
        )
    }

    fn записано(журнал: &Журнал) -> Vec<String> {
        журнал.borrow().clone()
    }

    #[test]
    fn суффикс_встаёт_перед_дорожкой_а_не_в_конец_имени() {
        assert_eq!(
            with_seq("2026-07-17_14-30_zoom.mic.wav", 2),
            "2026-07-17_14-30_zoom_2.mic.wav"
        );
        assert_eq!(
            with_seq("2026-07-17_14-30_zoom.system.wav", 3),
            "2026-07-17_14-30_zoom_3.system.wav"
        );
    }

    /// Имя без точек — случая нет, но деградировать надо предсказуемо,
    /// а не паникой на unwrap.
    #[test]
    fn суффикс_для_имени_без_точки_просто_дописывается() {
        assert_eq!(with_seq("noext", 2), "noext_2");
    }

    #[test]
    fn чистый_каталог_даёт_имена_ровно_по_спеке_без_суффикса() {
        let dir = ScratchDir::new("clean");
        let (mic, sys) = free_name_pair(&dir, момент(), "zoom").expect("подбор имён");
        assert_eq!(mic, "2026-07-17_14-30_zoom.mic.wav");
        assert_eq!(sys, "2026-07-17_14-30_zoom.system.wav");
    }

    /// Гвоздь задачи: вторая запись в ту же минуту не имеет права затереть первую.
    #[test]
    fn вторая_запись_в_ту_же_минуту_получает_суффикс_а_не_затирает_первую() {
        let dir = ScratchDir::new("collision");
        коснуться(&dir, "2026-07-17_14-30_zoom.mic.wav");
        коснуться(&dir, "2026-07-17_14-30_zoom.system.wav");

        let (mic, sys) = free_name_pair(&dir, момент(), "zoom").expect("подбор имён");
        assert_eq!(mic, "2026-07-17_14-30_zoom_2.mic.wav");
        assert_eq!(sys, "2026-07-17_14-30_zoom_2.system.wav");
        assert!(dir.join("2026-07-17_14-30_zoom.mic.wav").exists());
    }

    #[test]
    fn третья_запись_в_ту_же_минуту_считает_дальше() {
        let dir = ScratchDir::new("third");
        for name in [
            "2026-07-17_14-30_zoom.mic.wav",
            "2026-07-17_14-30_zoom.system.wav",
            "2026-07-17_14-30_zoom_2.mic.wav",
            "2026-07-17_14-30_zoom_2.system.wav",
        ] {
            коснуться(&dir, name);
        }
        let (mic, sys) = free_name_pair(&dir, момент(), "zoom").expect("подбор имён");
        assert_eq!(mic, "2026-07-17_14-30_zoom_3.mic.wav");
        assert_eq!(sys, "2026-07-17_14-30_zoom_3.system.wav");
    }

    /// Суффикс обязан быть общим: если занята хотя бы одна дорожка, номер
    /// пропускают ОБЕ. Иначе mic уехал бы в `_2`, а system остался бы без
    /// суффикса — и пара разъехалась бы по именам.
    #[test]
    fn занятость_одной_дорожки_сдвигает_обе() {
        let dir = ScratchDir::new("half");
        коснуться(&dir, "2026-07-17_14-30_zoom.system.wav");

        let (mic, sys) = free_name_pair(&dir, момент(), "zoom").expect("подбор имён");
        assert_eq!(mic, "2026-07-17_14-30_zoom_2.mic.wav");
        assert_eq!(sys, "2026-07-17_14-30_zoom_2.system.wav");
    }

    #[test]
    fn разные_источники_в_одну_минуту_не_конфликтуют() {
        let dir = ScratchDir::new("sources");
        коснуться(&dir, "2026-07-17_14-30_zoom.mic.wav");
        коснуться(&dir, "2026-07-17_14-30_zoom.system.wav");

        let (mic, _) = free_name_pair(&dir, момент(), "manual").expect("подбор имён");
        assert_eq!(mic, "2026-07-17_14-30_manual.mic.wav");
    }

    /// Каталога ещё нет (первый запуск) — это не ошибка: WavSink::create
    /// сделает create_dir_all, а свободно тут заведомо всё.
    #[test]
    fn несуществующий_каталог_не_ломает_подбор() {
        let dir = ScratchDir::new("missing");
        let sub = dir.join("nested");
        let (mic, _) = free_name_pair(&sub, момент(), "zoom").expect("подбор имён");
        assert_eq!(mic, "2026-07-17_14-30_zoom.mic.wav");
    }

    /// Privacy-инвариант: App::new не трогает микрофон. Тест держит это
    /// свойство честным — соблазн открыть потоки один раз в конструкторе и
    /// не гасить их реален (проще код, нет задержки на старте записи), но
    /// тогда индикатор мика в Windows горел бы всё время работы приложения.
    #[test]
    fn новый_app_не_открывает_потоки_захвата() {
        let ж = журнал();
        let app = стенд(&ж, Поломка::Нет, Vec::new());
        assert!(
            !app.audio.is_open(),
            "App::new не имеет права открывать микрофон — он берётся на детекте"
        );
        assert_eq!(app.state(), State::Idle);
        assert!(
            записано(&ж).is_empty(),
            "конструктор не должен трогать ни захват, ни диск"
        );
    }

    /// В Idle накопленное аудио обязано быть выброшено, а не осесть в кольце
    /// и не уехать на диск.
    ///
    /// Прежний вариант этого теста звал `pump_audio` на пустом `App` и
    /// проверял `state() == Idle` после функции, которая машину не трогает
    /// вовсе: при `streams: None` дренаж пуст по построению, так что тест
    /// падал бы только на панике. Здесь захват открыт и данные есть — то
    /// есть проверяется настоящее решение `pump_audio`, а не тавтология.
    #[test]
    fn pump_audio_в_idle_выбрасывает_аудио_а_не_копит_его() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, vec![(vec![1, 2, 3], vec![4, 5, 6])]);
        app.audio.open().expect("открыть подставной захват");

        app.pump_audio().expect("pump в Idle обязан быть безобиден");

        assert_eq!(app.state(), State::Idle);
        assert!(
            app.ring_mic.is_empty() && app.ring_sys.is_empty(),
            "в Idle кольцо не набирается: это состояние «мы не слушаем»"
        );
        assert!(
            записано(&ж).iter().all(|з| !з.starts_with("write:")),
            "в Idle на диск не уходит ничего, журнал: {:?}",
            записано(&ж)
        );
    }

    /// Кольцо набирается только в Armed — обратная сторона предыдущего теста,
    /// иначе «ничего не копим» проходило бы и у сломанного pump_audio.
    #[test]
    fn pump_audio_в_armed_набирает_кольцо() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, vec![(vec![1, 2, 3], vec![4, 5, 6])]);
        app.on_event(Event::SessionAppeared, None).expect("детект");
        assert_eq!(app.state(), State::Armed);

        app.pump_audio().expect("pump в Armed");

        assert_eq!(app.ring_mic.len(), 3, "кольцо обязано набираться в Armed");
        assert_eq!(app.ring_sys.len(), 3);
        assert!(
            записано(&ж).iter().all(|з| !з.starts_with("create:")),
            "до подтверждения на диск не создаётся ничего"
        );
    }

    /// Вопрос «Записать?» провисел без ответа, и запись начали позже — кнопкой,
    /// хоткеем или «Зайти и записать» из календаря. Начало записи — это начало
    /// звука в файле (кольцо, то есть секунды до ответа), а не момент вопроса:
    /// от `started` считаются и имя файла, и длительность в `.meta.json`.
    /// 30.11.2026 вопрос из 10:58 подтвердили в 15:00, и запись встречи
    /// 15:00–15:55 назвалась «10:58 · 4 ч 56 мин».
    #[test]
    fn запись_после_долгого_вопроса_начинается_с_кольца_а_не_с_вопроса() {
        let ж = журнал();
        let секунда: Vec<i16> = vec![1; SAMPLE_RATE as usize];
        let mut app = стенд(&ж, Поломка::Нет, vec![(секунда.clone(), секунда)]);
        app.on_event(Event::SessionAppeared, None).expect("детект");
        app.pump_audio().expect("кольцо набирается");
        // Вопрос задали четыре часа назад.
        app.started = Local::now() - chrono::Duration::hours(4);

        app.on_event(Event::ManualStart, None).expect("старт из Armed");

        let до_начала = Local::now() - app.started;
        assert!(
            до_начала >= chrono::Duration::milliseconds(900) && до_начала <= chrono::Duration::seconds(5),
            "начало — секунда кольца до старта, а не момент вопроса: {до_начала}"
        );
    }

    // ---- watchdog system-дорожки --------------------------------------------
    //
    // Тики, а не `Instant`/сон: `SYS_WATCHDOG_TICKS` считает вызовы
    // `pump_audio`, поэтому весь порог проверяется мгновенно, без единой
    // реальной секунды ожидания. См. докблок константы — почему тики, а не
    // время.

    /// Гвоздь всей задачи: ровно на `SYS_WATCHDOG_TICKS`-м пустом тике
    /// watchdog обязан позвать переподключение, не раньше.
    #[test]
    fn watchdog_переподключает_ровно_на_пороговом_тике() {
        let ж = журнал();
        let тиков = SYS_WATCHDOG_TICKS as usize;
        let mut app = стенд_watchdog(&ж, (vec![1], Vec::new()), false, тиков);
        app.on_event(Event::SessionAppeared, None).expect("детект");

        for i in 1..тиков {
            app.pump_audio().expect("pump на пустой system-дорожке");
            assert!(
                !записано(&ж).contains(&"audio:reopen_loopback".to_string()),
                "переподключение случилось раньше порога, на тике {i}"
            );
        }
        app.pump_audio().expect("pump на пороговом тике");
        assert_eq!(
            записано(&ж)
                .iter()
                .filter(|з| *з == "audio:reopen_loopback")
                .count(),
            1,
            "на пороговом тике переподключение обязано случиться ровно один раз"
        );
    }

    /// Обратная сторона предыдущего теста: чтобы «не раньше» не проходило
    /// случайно из-за бага, который вообще никогда не дёргает reopen.
    #[test]
    fn watchdog_не_молчит_вечно_если_дорожка_и_правда_мертва() {
        let ж = журнал();
        let тиков = SYS_WATCHDOG_TICKS as usize * 2;
        let mut app = стенд_watchdog(&ж, (vec![1], Vec::new()), false, тиков);
        app.on_event(Event::SessionAppeared, None).expect("детект");

        for _ in 0..тиков {
            app.pump_audio().expect("pump на мёртвой system-дорожке");
        }
        assert_eq!(
            записано(&ж)
                .iter()
                .filter(|з| *з == "audio:reopen_loopback")
                .count(),
            2,
            "за два полных порога подряд переподключение обязано случиться дважды — \
             счётчик сбрасывается после каждой попытки, а не останавливается навсегда"
        );
    }

    /// Настоящие данные (пусть и от одного пакета) обязаны сбрасывать счётчик
    /// молчания — иначе пауза в разговоре, растянутая на несколько тиков
    /// дважды подряд, ошибочно сложится в порог, которого на самом деле не
    /// было ни разу целиком.
    #[test]
    fn watchdog_сбрасывает_счётчик_живыми_данными() {
        let ж = журнал();
        let половина = SYS_WATCHDOG_TICKS as usize - 1;
        let mut очередь: Vec<(Vec<i16>, Vec<i16>)> =
            std::iter::repeat((vec![1], Vec::new())).take(половина).collect();
        очередь.push((vec![1], vec![9])); // один живой пакет посередине
        очередь.extend(std::iter::repeat((vec![1], Vec::new())).take(половина));

        let mut app = стенд(&ж, Поломка::Нет, очередь);
        app.on_event(Event::SessionAppeared, None).expect("детект");

        for _ in 0..(половина * 2 + 1) {
            app.pump_audio().expect("pump watchdog-серии со сбросом");
        }
        assert!(
            !записано(&ж).contains(&"audio:reopen_loopback".to_string()),
            "ни одна из двух половин порога не набралась целиком — переподключения быть не должно"
        );
    }

    /// Гейт по `is_open()`: закрытый захват (обычный `Idle`) не имеет права
    /// копить молчание тиками и однажды выстрелить `reopen_loopback` в
    /// пустоту — потоков там попросту нет.
    #[test]
    fn watchdog_не_копит_молчание_пока_захват_закрыт() {
        let ж = журнал();
        let тиков = SYS_WATCHDOG_TICKS as usize * 2;
        let mut app = стенд(&ж, Поломка::Нет, Vec::new());
        assert!(!app.audio.is_open(), "стенд стартует в Idle с закрытым захватом");

        for _ in 0..тиков {
            app.pump_audio().expect("pump в Idle с закрытым захватом");
        }
        assert!(
            записано(&ж).is_empty(),
            "в Idle с закрытым захватом watchdog не имеет права трогать audio вообще"
        );
    }

    /// Провал переподключения — деградация, а не отказ всего `pump_audio`:
    /// та же логика приоритета, что у `_silence`/`_sys` в `CpalAudio` —
    /// пропавшая system-дорожка дешевле остановленной записи.
    #[test]
    fn watchdog_переживает_неудачное_переподключение() {
        let ж = журнал();
        let тиков = SYS_WATCHDOG_TICKS as usize;
        let mut app = стенд_watchdog(&ж, (vec![1], Vec::new()), true, тиков);
        app.on_event(Event::SessionAppeared, None).expect("детект");

        for _ in 0..тиков {
            app.pump_audio()
                .expect("неудачный reopen_loopback не имеет права ронять pump_audio");
        }
        assert!(
            записано(&ж).contains(&"audio:reopen_loopback".to_string()),
            "переподключение обязано быть попыткой, даже если она провалится"
        );
    }

    /// Гейт по `has_system()`: без разрешения на захват системного звука
    /// (`MacAudio` без тапа) дорожки нет легитимно, а не по обрыву — watchdog
    /// не имеет права копить молчание и звать `reopen_loopback` в пустоту.
    #[test]
    fn watchdog_не_копит_молчание_без_системного_звука() {
        let ж = журнал();
        let тиков = SYS_WATCHDOG_TICKS as usize * 2;
        let звук = std::iter::repeat((vec![1], Vec::new())).take(тиков).collect();
        let mut app = стенд_с_системой(&ж, Поломка::Нет, звук, false);
        app.audio
            .open()
            .expect("открыть подставной захват без системной дорожки");

        for _ in 0..тиков {
            app.pump_audio().expect("pump без системной дорожки");
        }
        assert!(
            !записано(&ж).contains(&"audio:reopen_loopback".to_string()),
            "без разрешения на системный звук watchdog не имеет права звать reopen_loopback"
        );
    }

    // ---- watchdog микрофона и тишина на месте обрыва ------------------------

    fn переоткрытий_mic(ж: &Журнал) -> usize {
        записано(ж).iter().filter(|з| *з == "audio:reopen_mic").count()
    }

    /// 30.11.2026: микрофон открыт, но не присылает ни сэмпла — его надо
    /// открыть заново, а не ждать часами.
    #[test]
    fn молчащий_микрофон_открывается_заново_на_пороге() {
        let ж = журнал();
        let тиков = MIC_WATCHDOG_TICKS as usize;
        let mut app = стенд_watchdog(&ж, (Vec::new(), vec![1]), false, тиков);
        app.on_event(Event::SessionAppeared, None).expect("детект");
        for _ in 1..тиков {
            app.pump_audio().unwrap();
        }
        assert_eq!(переоткрытий_mic(&ж), 0, "раньше порога не трогаем");
        app.pump_audio().unwrap();
        assert_eq!(переоткрытий_mic(&ж), 1);
    }

    /// Мёртвый микрофон не дёргается каждые 5 секунд часами: ожидание между
    /// попытками удваивается.
    #[test]
    fn мёртвый_микрофон_пробуется_всё_реже() {
        let ж = журнал();
        let тиков = (MIC_WATCHDOG_TICKS * 3) as usize; // 25 + 50 = две попытки, третья ещё не пора
        let mut app = стенд_watchdog(&ж, (Vec::new(), vec![1]), false, тиков);
        app.on_event(Event::SessionAppeared, None).expect("детект");
        for _ in 0..тиков {
            app.pump_audio().unwrap();
        }
        assert_eq!(переоткрытий_mic(&ж), 2);
    }

    /// Живой микрофон (в тишине он присылает нули, а не пустоту) не трогается.
    #[test]
    fn живой_микрофон_не_переоткрывается() {
        let ж = журнал();
        let тиков = MIC_WATCHDOG_TICKS as usize * 2;
        let mut app = стенд_watchdog(&ж, (vec![0], vec![1]), false, тиков);
        app.on_event(Event::SessionAppeared, None).expect("детект");
        for _ in 0..тиков {
            app.pump_audio().unwrap();
        }
        assert_eq!(переоткрытий_mic(&ж), 0);
    }

    #[test]
    fn обрыв_дорожки_заполняется_тишиной() {
        let t0 = Instant::now();
        let сек = |s: f64| t0 + std::time::Duration::from_secs_f64(s);
        let пакет = SAMPLE_RATE as usize / 5; // 200 мс
        let mut gap = GapFill::default();
        gap.start(t0);
        assert_eq!(gap.before(пакет, сек(0.2)), 0, "обычный пакет");
        assert_eq!(gap.before(0, сек(3.0)), 0, "пустой тик ничего не вставляет сам");
        // Поток молчал с 0.2 до 5.2 с, пришёл пакет на 200 мс: не пришло 4.8 с.
        assert_eq!(gap.before(пакет, сек(5.2)), (SAMPLE_RATE as f64 * 4.8).round() as usize);
        assert_eq!(gap.before(пакет, сек(5.4)), 0);
    }

    /// Стоял цикл, а не поток: в каналах накопился весь звук за паузу, и
    /// вставлять нечего — иначе дорожка ушла бы вперёд второй.
    #[test]
    fn задержка_цикла_не_считается_обрывом() {
        let t0 = Instant::now();
        let mut gap = GapFill::default();
        gap.start(t0);
        let три_секунды = SAMPLE_RATE as usize * 3;
        assert_eq!(gap.before(три_секунды, t0 + std::time::Duration::from_secs(3)), 0);
    }

    #[test]
    fn молчание_до_самого_стопа_дописывается_в_конец() {
        let t0 = Instant::now();
        let mut gap = GapFill::default();
        gap.start(t0);
        assert_eq!(gap.tail(t0 + std::time::Duration::from_millis(300)), 0);
        assert_eq!(gap.tail(t0 + std::time::Duration::from_secs(10)), SAMPLE_RATE as usize * 10);
        gap.stop();
        assert_eq!(gap.tail(t0 + std::time::Duration::from_secs(10)), 0, "не пишется — не дописываем");
    }

    /// Вопрос висел, пока микрофон молчал (кольцо микрофона пустое), — дорожки
    /// всё равно начинаются вместе: короткое кольцо дополняется тишиной спереди.
    #[test]
    fn кольца_разной_длины_выравниваются_по_концу() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, vec![(Vec::new(), vec![1; 1600])]);
        app.on_event(Event::SessionAppeared, None).expect("детект");
        app.pump_audio().unwrap();
        app.on_event(Event::UserConfirmed, None).expect("подтверждение");
        let записи = записано(&ж);
        assert!(записи.contains(&"write:mic:1600:тишина".to_string()), "{записи:?}");
        assert!(записи.contains(&"write:system:1600".to_string()), "{записи:?}");
    }

    // ---- Захват без системной дорожки (отказ в разрешении на macOS) --------

    /// Отказ в разрешении на захват системного звука не имеет права породить
    /// вторую дорожку.
    ///
    /// Без этого на диск легла бы пара файлов, из которых второй открывается,
    /// весит заголовок и играет тишину. Человек, у которого запись «наполовину
    /// пустая», читает это как поломку записи, а не как отсутствие разрешения,
    /// — то есть чинит не то. Дорожки, которой нет, не должно быть и в файлах.
    #[test]
    fn без_системного_звука_создаётся_только_дорожка_микрофона() {
        let ж = журнал();
        let mut app = стенд_с_системой(&ж, Поломка::Нет, Vec::new(), false);
        app.on_event(Event::ManualStart, None)
            .expect("ручной старт");
        assert_eq!(app.state(), State::Recording(Trigger::Manual));

        let создано: Vec<_> = записано(&ж)
            .into_iter()
            .filter(|з| з.starts_with("create:"))
            .collect();
        assert_eq!(
            создано,
            vec!["create:mic".to_string()],
            "без тапа системная дорожка не создаётся вовсе, журнал: {:?}",
            записано(&ж)
        );
    }

    /// Обратная сторона предыдущего теста. Без неё «создана одна дорожка»
    /// проходило бы и у кода, который перестал создавать вторую ВСЕГДА, — то
    /// есть тихо сломал бы запись системного звука на обеих платформах.
    #[test]
    fn с_системным_звуком_создаются_обе_дорожки() {
        let ж = журнал();
        let mut app = стенд_с_системой(&ж, Поломка::Нет, Vec::new(), true);
        app.on_event(Event::ManualStart, None)
            .expect("ручной старт");

        let создано: Vec<_> = записано(&ж)
            .into_iter()
            .filter(|з| з.starts_with("create:"))
            .collect();
        assert_eq!(
            создано,
            vec!["create:mic".to_string(), "create:system".to_string()],
            "журнал: {:?}",
            записано(&ж)
        );
    }

    /// Запись без второй дорожки обязана идти и закрываться штатно, а не
    /// падать на отсутствующем `sink_sys`.
    ///
    /// Проверяется именно `write` в дорожку микрофона: `pump_audio` пропускает
    /// обе через `if let Some(w)`, поэтому «ничего не упало» само по себе
    /// доказывало бы и то, что не пишется НИЧЕГО.
    ///
    /// Порций в очереди две, а не одна, по той же причине, что и в тестах на
    /// кольцо: первую забирает `discard_pending_audio` между `open()` и
    /// `open_sinks()`.
    #[test]
    fn без_системного_звука_запись_микрофона_идёт_и_закрывается() {
        let ж = журнал();
        let mut app = стенд_с_системой(
            &ж,
            Поломка::Нет,
            vec![(vec![9, 9], Vec::new()), (vec![1, 2, 3], Vec::new())],
            false,
        );
        app.on_event(Event::ManualStart, None)
            .expect("ручной старт");
        app.pump_audio().expect("прокачка без системной дорожки");
        app.on_event(Event::ManualStop, None).expect("стоп");

        let ж = записано(&ж);
        assert!(
            ж.contains(&"write:mic:3".to_string()),
            "микрофон обязан писаться, и именно этими сэмплами, журнал: {ж:?}"
        );
        assert!(
            ж.iter().all(|з| !з.starts_with("write:system")
                && !з.starts_with("create:system")
                && !з.starts_with("finalize:system")),
            "системной дорожки нет — ни создания, ни записи, ни финализации, \
             журнал: {ж:?}"
        );
        assert!(
            ж.contains(&"finalize:mic".to_string()),
            "дорожка микрофона обязана быть финализирована, журнал: {ж:?}"
        );
    }

    // ---- current_recording: кто сейчас пишется ------------------------------

    /// В покое current_recording() честно отвечает «никто».
    #[test]
    fn покой_это_отсутствие_текущей_записи() {
        let ж = журнал();
        let app = стенд(&ж, Поломка::Нет, Vec::new());
        assert_eq!(app.current_recording(), None);
    }

    /// Ровно во время записи — и только тогда — current_recording() отвечает
    /// парой (папка, основа), а не пустотой и не старым значением от прошлой
    /// встречи.
    #[test]
    fn во_время_записи_current_recording_известен() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, Vec::new());
        app.on_event(Event::ManualStart, None)
            .expect("ручной старт");
        let (folder, base) = app
            .current_recording()
            .expect("во время записи текущая запись обязана быть известна");
        assert!(!folder.is_empty(), "месячная папка не может быть пустой");
        assert!(
            base.contains(&folder[..4]),
            "основа имени начинается с той же даты, что и месячная папка: {base} / {folder}"
        );

        app.on_event(Event::ManualStop, None).expect("стоп");
        assert_eq!(
            app.current_recording(),
            None,
            "запись кончилась — «пишется прямо сейчас» больше не про неё"
        );
    }

    /// Провал открытия дорожек не имеет права оставить current_recording()
    /// висящим на файле, которого нет: `close_sinks` внутри `reset_to_idle`
    /// обязан снять его так же безусловно, как приводит машину в `Idle`.
    #[test]
    fn провал_открытия_не_оставляет_текущую_запись_висеть() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::НеОткрывается, Vec::new());
        app.on_event(Event::ManualStart, None)
            .expect_err("открытие дорожек обязано упасть");
        assert_eq!(
            app.current_recording(),
            None,
            "файлов нет — current_recording не может указывать на призрак"
        );
    }

    // ---- Important 2 ревью: машина и мир не расходятся при ошибке ----------

    /// Провал открытия файлов не имеет права оставить машину в `Recording`.
    ///
    /// Без сброса состояние было бы `Recording(Auto)` при `sink_* = None`:
    /// `pump_audio` через `if let Some(w)` молча вернул бы `Ok`, ничего не
    /// записав, и `close_sinks` с двумя `None` — тоже `Ok`, без единого файла.
    /// Отказ выглядел бы как успех, а в Task 7 — как живой GUI с горящим
    /// индикатором мика, который ничего не пишет.
    #[test]
    fn провал_открытия_файла_не_оставляет_машину_в_записи() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::НеОткрывается, Vec::new());
        app.on_event(Event::SessionAppeared, None).expect("детект");
        assert_eq!(app.state(), State::Armed);
        assert!(app.audio.is_open(), "на детекте микрофон берётся");

        let err = app
            .on_event(Event::UserConfirmed, None)
            .expect_err("открытие дорожек обязано упасть");
        assert!(
            err.to_string().contains("не удалось открыть дорожку"),
            "наверх обязана уйти первая, настоящая причина, а не подмена: {err}"
        );

        assert_eq!(
            app.state(),
            State::Idle,
            "машина не имеет права остаться в Recording, когда файлов нет"
        );
        assert!(
            !app.audio.is_open(),
            "запись не начата — микрофон обязан быть отпущен, индикатор погашен"
        );
        assert!(
            app.sink_mic.is_none() && app.sink_sys.is_none(),
            "синков нет — и машина обязана говорить о мире то же самое"
        );
    }

    /// Та же ошибка, но с точки зрения последствий: после провала `pump_audio`
    /// не должен изображать запись. Это и есть та «тихая» половина баги —
    /// сама по себе она возвращает Ok и потому незаметна.
    #[test]
    fn после_провала_открытия_файла_pump_audio_ничего_не_изображает() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::НеОткрывается, vec![(vec![1, 2], vec![3, 4])]);
        app.on_event(Event::SessionAppeared, None).expect("детект");
        app.on_event(Event::UserConfirmed, None)
            .expect_err("открытие дорожек обязано упасть");

        app.pump_audio().expect("pump после сброса безобиден");

        assert_eq!(app.state(), State::Idle);
        assert!(
            записано(&ж).iter().all(|з| !з.starts_with("write:")),
            "писать некуда, и делать вид, что пишем, нельзя: {:?}",
            записано(&ж)
        );
    }

    /// Провал взятия микрофона на детекте — тот же инвариант с другого конца:
    /// машина не имеет права уйти в Armed, если захват не открылся.
    #[test]
    fn провал_взятия_микрофона_не_оставляет_машину_в_armed() {
        let ж = журнал();
        let mut app = App::with_backends(
            PathBuf::from("."),
            Box::new(МикЗанят),
            Box::new(ФейкSinks {
                журнал: ж.clone(),
                поломка: Поломка::Нет,
            }),
        );

        app.on_event(Event::SessionAppeared, None)
            .expect_err("взятие микрофона обязано упасть");

        assert_eq!(
            app.state(),
            State::Idle,
            "Armed означает «мы слушаем»; если микрофон не взят, это ложь"
        );
    }

    // ---- Important 3 ревью: инварианты закрытия ---------------------------

    /// `FinalizeDone` обязан уйти в машину даже когда закрытие файла упало.
    ///
    /// Зовём `apply` напрямую, а не через `on_event`: `on_event` ловит ошибку
    /// и сбрасывает машину в Idle своей страховкой (`reset_to_idle`), поэтому
    /// сквозь него контракт самого `apply` не виден — тест был бы зелёным в
    /// обе стороны. Проверяется именно `apply`: он обязан соблюдать контракт
    /// `State::Finalizing` («FinalizeDone присылают ВСЕГДА, включая провал
    /// закрытия») своими силами, а не в расчёте на страховку снаружи.
    ///
    /// Без этого машина навсегда осталась бы в `Finalizing`: легальный выход
    /// оттуда ровно один, и приложение молча перестало бы писать что-либо.
    #[test]
    fn finalize_done_уходит_в_машину_даже_если_закрытие_упало() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::НеФинализируется, Vec::new());
        app.on_event(Event::ManualStart, None)
            .expect("ручной старт");
        assert_eq!(app.state(), State::Recording(Trigger::Manual));

        let action = app.machine.handle(Event::ManualStop);
        assert_eq!(action, Action::CloseFile);
        assert_eq!(app.state(), State::Finalizing);

        let err = app.apply(action).expect_err("финализация обязана упасть");
        assert!(err.to_string().contains("финализация провалилась"));
        assert_eq!(
            app.state(),
            State::Idle,
            "машина застряла в Finalizing: выход оттуда только по FinalizeDone, \
             и прислать его обязаны даже при ошибке закрытия"
        );
    }

    /// Обе дорожки финализируются, даже если запись хвоста в первую упала.
    ///
    /// hound пишет длину данных в заголовок только на `finalize()`. Без него
    /// на диске остаётся WAV, который существует, весит сколько надо,
    /// открывается плеером — и играет тишину. Ошибка в mic не имеет права
    /// утащить за собой system.
    #[test]
    fn обе_дорожки_финализируются_даже_если_хвост_в_первую_не_записался() {
        let ж = журнал();
        let mut app = стенд(
            &ж,
            Поломка::ХвостMicНеПишется,
            vec![(vec![1, 2, 3], vec![4, 5, 6])],
        );
        app.on_event(Event::ManualStart, None)
            .expect("ручной старт");

        app.on_event(Event::ManualStop, None)
            .expect_err("запись хвоста в mic обязана упасть");

        let ж = записано(&ж);
        assert!(
            ж.contains(&"write-err:mic".to_string()),
            "тест бессмысленен, если хвост в mic не падал: {ж:?}"
        );
        assert!(
            ж.contains(&"finalize:mic".to_string()),
            "дорожка mic обязана быть финализирована даже после ошибки записи \
             хвоста — иначе заголовок остаётся с нулевой длиной и WAV играет \
             тишину: {ж:?}"
        );
        assert!(
            ж.contains(&"finalize:system".to_string()),
            "ошибка в mic не имеет права утащить за собой финализацию system: {ж:?}"
        );
    }

    /// Хвост дописывается во вторую дорожку, даже если первая упала: беда с
    /// mic не должна стоить system её последних сэмплов.
    ///
    /// Порций в очереди две, а не одна: первую забирает `discard_pending_audio`
    /// на старте записи (звук до нажатия), хвостом становится вторая.
    /// Проверяемый инвариант от этого не изменился — изменилось только то,
    /// какая порция играет роль хвоста.
    #[test]
    fn хвост_во_вторую_дорожку_пишется_даже_если_первая_упала() {
        let ж = журнал();
        let mut app = стенд(
            &ж,
            Поломка::ХвостMicНеПишется,
            vec![(vec![9, 9], vec![9, 9]), (vec![1, 2, 3], vec![4, 5, 6])],
        );
        app.on_event(Event::ManualStart, None)
            .expect("ручной старт");
        app.on_event(Event::ManualStop, None)
            .expect_err("запись хвоста в mic обязана упасть");

        assert!(
            записано(&ж).contains(&"write:system:3".to_string()),
            "хвост system обязан быть дописан: {:?}",
            записано(&ж)
        );
    }

    /// Отказ отпускает микрофон немедленно и не оставляет на диске ничего.
    #[test]
    fn отказ_отпускает_микрофон_и_не_пишет_на_диск() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, vec![(vec![1, 2, 3], vec![4, 5, 6])]);
        app.on_event(Event::SessionAppeared, None).expect("детект");
        app.pump_audio().expect("набрать кольцо");
        assert!(app.audio.is_open(), "на детекте микрофон берётся");
        assert!(!app.ring_mic.is_empty(), "кольцо набралось");

        app.on_event(Event::UserDeclined, None).expect("отказ");

        assert_eq!(app.state(), State::Idle);
        assert!(
            !app.audio.is_open(),
            "отказ обязан отпустить микрофон немедленно — индикатор гаснет"
        );
        assert!(
            app.ring_mic.is_empty() && app.ring_sys.is_empty(),
            "кольцо обязано быть выброшено"
        );
        assert!(
            записано(&ж).iter().all(|з| !з.starts_with("create:")),
            "на диск не должно попасть ничего: {:?}",
            записано(&ж)
        );
    }

    /// Закрытие файла тоже отпускает микрофон: после стопа приложение не
    /// слушает, и индикатор обязан погаснуть.
    #[test]
    fn закрытие_файла_отпускает_микрофон() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, Vec::new());
        app.on_event(Event::ManualStart, None)
            .expect("ручной старт");
        assert!(app.audio.is_open());

        app.on_event(Event::ManualStop, None).expect("стоп");

        assert_eq!(app.state(), State::Idle);
        assert!(
            !app.audio.is_open(),
            "после закрытия файла микрофон обязан быть отпущен"
        );
        let ж = записано(&ж);
        assert!(
            ж.contains(&"finalize:mic".to_string()) && ж.contains(&"finalize:system".to_string()),
            "обе дорожки обязаны быть финализированы на нормальном пути: {ж:?}"
        );
    }

    /// Сессия исчезла до ответа — кольцо выброшено, микрофон отпущен, на диск
    /// не попало ничего. Тот же инвариант, что и у отказа, но по событию от
    /// детектора: именно этот путь ломался само-детектом (см. `main.rs`).
    #[test]
    fn уход_сессии_до_ответа_выбрасывает_кольцо_и_отпускает_микрофон() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, vec![(vec![1, 2, 3], vec![4, 5, 6])]);
        app.on_event(Event::SessionAppeared, None).expect("детект");
        app.pump_audio().expect("набрать кольцо");

        app.on_event(Event::SessionGone, None).expect("сессия ушла");

        assert_eq!(app.state(), State::Idle);
        assert!(!app.audio.is_open(), "микрофон обязан быть отпущен");
        assert!(app.ring_mic.is_empty() && app.ring_sys.is_empty());
        assert!(
            записано(&ж).iter().all(|з| !з.starts_with("create:")),
            "на диск не должно попасть ничего: {:?}",
            записано(&ж)
        );
    }

    /// Подтверждение сливает кольцо в файл — то, ради чего кольцо и заведено:
    /// в записи слышно то, что было до ответа `y`.
    #[test]
    fn подтверждение_сливает_кольцо_в_файл() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, vec![(vec![1, 2, 3], vec![4, 5, 6])]);
        app.on_event(Event::SessionAppeared, None).expect("детект");
        app.pump_audio().expect("набрать кольцо");

        app.on_event(Event::UserConfirmed, None)
            .expect("подтверждение");

        assert_eq!(app.state(), State::Recording(Trigger::Auto));
        let ж = записано(&ж);
        assert!(
            ж.contains(&"write:mic:3".to_string()) && ж.contains(&"write:system:3".to_string()),
            "кольцо обязано уйти в начало файла: {ж:?}"
        );
    }

    // ---- звук до нажатия «записать» ---------------------------------------
    //
    // Регресс на дефект, найденный ручной проверкой Task 4 на живом железе:
    // системная дорожка вышла на 5119 сэмплов (0.32 с) длиннее микрофонной при
    // одновременном закрытии обеих. `pump_audio` дренирует каналы ДО разбора
    // состояния, поэтому на тике перехода в `Recording` в файл уезжало всё, что
    // натекло с прошлого тика, — то есть звук ДО нажатия.
    //
    // Обе проверки падают на коде без `discard_pending_audio`.

    /// Первая порция — «до нажатия», вторая — уже запись. В файл обязана уйти
    /// только вторая.
    #[test]
    fn ручной_старт_не_пишет_звук_накопленный_до_нажатия() {
        let ж = журнал();
        let mut app = стенд(
            &ж,
            Поломка::Нет,
            vec![
                (vec![1, 2, 3], vec![4, 5, 6, 7]),
                (vec![8, 9], vec![10, 11]),
            ],
        );

        app.on_event(Event::ManualStart, None)
            .expect("старт записи");
        app.pump_audio().expect("прокачка");

        let ж = записано(&ж);
        assert!(
            ж.contains(&"write:system:2".to_string()),
            "запись после нажатия обязана попасть в файл: {ж:?}"
        );
        assert!(
            ж.contains(&"write:mic:2".to_string()),
            "запись после нажатия обязана попасть в файл: {ж:?}"
        );
        assert!(
            !ж.contains(&"write:system:4".to_string()),
            "звук ДО нажатия уехал в системную дорожку: {ж:?}"
        );
        assert!(
            !ж.contains(&"write:mic:3".to_string()),
            "звук ДО нажатия уехал в микрофонную дорожку: {ж:?}"
        );
    }

    /// Худший случай той же баги, и он про приватность, а не про выравнивание.
    ///
    /// Если до старта была включена проверка микрофона, то микрофон уже открыт и
    /// его канал уже полон — то есть в файл уезжал бы кусок ГОЛОСА, записанный
    /// до того, как человек нажал «записать». На macOS то же верно для системной
    /// дорожки всегда: тап течёт с запуска приложения независимо от проверки.
    #[test]
    fn старт_после_проверки_микрофона_не_пишет_голос_до_нажатия() {
        let ж = журнал();
        let mut app = стенд(
            &ж,
            Поломка::Нет,
            vec![
                (vec![100, 101, 102, 103, 104], vec![200, 201]),
                (vec![7], vec![8]),
            ],
        );

        app.set_monitor(true).expect("включить проверку");
        app.on_event(Event::ManualStart, None)
            .expect("старт записи");
        app.pump_audio().expect("прокачка");

        let ж = записано(&ж);
        assert!(
            !ж.contains(&"write:mic:5".to_string()),
            "голос, звучавший во время проверки до нажатия, уехал в файл: {ж:?}"
        );
        assert!(
            ж.contains(&"write:mic:1".to_string()) && ж.contains(&"write:system:1".to_string()),
            "после нажатия запись обязана идти как обычно: {ж:?}"
        );
    }

    /// Обратная сторона: путь автодетекта эта правка не трогает. Кольцо —
    /// сознательная предзапись, и `FlushRingToFile` обязан отдать в файл ровно
    /// то, что в нём накопилось.
    ///
    /// Дублирует `подтверждение_сливает_кольцо_в_файл` не по лени, а по адресу:
    /// тот тест сторожит саму фичу кольца, этот — то, что `discard_pending_audio`
    /// на неё не распространился. Сломай кто-нибудь границу (позови сброс из
    /// `Action::StartRingBuffer`) — упадёт именно он, и текст скажет почему.
    #[test]
    fn автодетект_сохраняет_предзапись_кольца() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, vec![(vec![1, 2, 3], vec![4, 5, 6])]);

        app.on_event(Event::SessionAppeared, None).expect("детект");
        app.pump_audio().expect("набрать кольцо");
        app.on_event(Event::UserConfirmed, None)
            .expect("подтверждение");

        let ж = записано(&ж);
        assert!(
            ж.contains(&"write:mic:3".to_string()) && ж.contains(&"write:system:3".to_string()),
            "предзапись кольца — фича, а не баг: она обязана уйти в файл целиком: {ж:?}"
        );
    }

    // ---- выбор устройства -------------------------------------------------

    #[test]
    fn выбор_устройства_доезжает_до_захвата() {
        let ж = журнал();
        let (mut app, выбор) = стенд_с_устройством(&ж, None);
        app.set_mic_device(DeviceChoice::Id("{0.0.1.00000000}.{guid}".into()));
        assert_eq!(
            *выбор.borrow(),
            Some(DeviceChoice::Id("{0.0.1.00000000}.{guid}".into())),
            "App не хранит выбор сам — он обязан уехать в AudioIo"
        );
    }

    /// В `Idle` смена устройства применяется к ближайшей записи, откладывать
    /// нечего — флаг обязан остаться снятым, иначе окно соврёт наоборот.
    #[test]
    fn смена_устройства_в_покое_ничего_не_откладывает() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, Vec::new());
        app.set_mic_device(DeviceChoice::Id("{0.0.1.00000000}.{guid}".into()));
        assert!(!app.mic_change_deferred());
    }

    /// Стенд, у которого новый микрофон не открывается посреди записи.
    fn стенд_мик_не_открывается(журнал: &Журнал) -> App {
        App::with_backends(
            PathBuf::from("."),
            Box::new(ФейкAudio {
                журнал: журнал.clone(),
                открыт: false,
                очередь: Vec::new(),
                выбор: Rc::new(RefCell::new(None)),
                подмена: None,
                reopen_падает: false,
                reopen_mic_падает: true,
                есть_система: true,
            }),
            Box::new(ФейкSinks {
                журнал: журнал.clone(),
                поломка: Поломка::Нет,
            }),
        )
    }

    /// Главный случай: смена под записью применяется сразу, тем же файлом —
    /// пересобирается только микрофон, запись не останавливается.
    #[test]
    fn смена_устройства_под_записью_применяется_на_лету() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, Vec::new());
        app.on_event(Event::ManualStart, None).expect("старт записи");
        let до = ж.borrow().len();
        app.set_mic_device(DeviceChoice::Id("{0.0.1.00000000}.{guid}".into()));
        assert!(!app.mic_change_deferred(), "откладывать нечего — устройство уже сменилось");
        assert!(app.take_mic_switched(), "интерфейсу пора сказать о смене");
        assert!(!app.take_mic_switched(), "сообщается один раз");
        assert_eq!(
            ж.borrow()[до..].to_vec(),
            vec!["audio:reopen_mic".to_string()],
            "ни закрытия захвата, ни новых файлов — только пересборка микрофона"
        );
        assert!(app.current_recording().is_some(), "запись идёт дальше");
    }

    /// «Как в системе» — такой же выбор, и он тоже переключается на лету.
    #[test]
    fn возврат_к_системному_микрофону_тоже_на_лету() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, Vec::new());
        app.on_event(Event::ManualStart, None).expect("старт записи");
        app.set_mic_device(DeviceChoice::Default);
        assert!(app.take_mic_switched());
        assert!(!app.mic_change_deferred());
    }

    /// Новое устройство не открылось — пишется прежнее, и это видно. Молчание
    /// здесь однажды стоило 46 минут записи не тем микрофоном.
    #[test]
    fn не_открылся_новый_микрофон_пишется_прежний_и_это_видно() {
        let ж = журнал();
        let mut app = стенд_мик_не_открывается(&ж);
        app.on_event(Event::ManualStart, None).expect("старт записи");
        app.set_mic_device(DeviceChoice::Id("{0.0.1.00000000}.{guid}".into()));
        assert!(app.mic_change_deferred(), "запись идёт на прежнем устройстве — интерфейс обязан это сказать");
        assert!(!app.take_mic_switched());
        assert!(app.current_recording().is_some(), "отказ нового микрофона запись не роняет");
    }

    /// Заметка живёт ровно столько, сколько идёт запись, которая новое
    /// устройство не использует: следующая возьмёт уже его.
    #[test]
    fn конец_записи_снимает_отложенность() {
        let ж = журнал();
        let mut app = стенд_мик_не_открывается(&ж);
        app.on_event(Event::ManualStart, None).expect("старт записи");
        app.set_mic_device(DeviceChoice::Id("{0.0.1.00000000}.{guid}".into()));
        assert!(app.mic_change_deferred(), "предусловие теста");
        app.on_event(Event::ManualStop, None).expect("стоп записи");
        assert!(!app.mic_change_deferred());
    }

    /// Проверка микрофона в покое тоже слушает новое устройство сразу.
    #[test]
    fn смена_во_время_проверки_пересобирает_микрофон() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, Vec::new());
        app.set_monitor(true).expect("проверка");
        app.set_mic_device(DeviceChoice::Default);
        assert!(ж.borrow().contains(&"audio:reopen_mic".to_string()));
        assert!(!app.mic_change_deferred());
    }

    #[test]
    fn подмена_устройства_видна_снаружи() {
        let ж = журнал();
        let (app, _) = стенд_с_устройством(&ж, Some("Headset (Boss Bose)"));
        assert_eq!(app.device_warning().as_deref(), Some("Headset (Boss Bose)"));
    }

    #[test]
    fn без_подмены_предупреждения_нет() {
        let ж = журнал();
        let (app, _) = стенд_с_устройством(&ж, None);
        assert_eq!(app.device_warning(), None);
    }

    // ---- проверка микрофона и уровень --------------------------------------

    /// Инвариант микрофона: в Idle потоки открыты, только если явно попросили
    /// их послушать.
    #[test]
    fn проверка_открывает_и_закрывает_микрофон_в_idle() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, Vec::new());
        assert!(!app.audio.is_open(), "в Idle микрофон отпущен");
        app.set_monitor(true).expect("включение проверки");
        assert!(app.audio.is_open());
        app.set_monitor(false).expect("выключение проверки");
        assert!(!app.audio.is_open());
    }

    /// БЛОКЕР ревью: провал `open()` (устройство занято, исчезло) не имеет
    /// права оставить `is_monitoring() == true` при закрытых потоках. Без
    /// фикса в тот же тик в окно ушло бы `{mic: 0, system: 0, monitoring:
    /// true}` — кнопка «Остановить проверку», полоски на нуле, неотличимо от
    /// «микрофон не слышит», ровно то, от чего обещает защищать `drain_ctl`.
    #[test]
    fn провал_включения_проверки_не_оставляет_флаг_включённым() {
        let mut app = App::with_backends(
            PathBuf::from("."),
            Box::new(МикЗанят),
            Box::new(ФейкSinks {
                журнал: журнал(),
                поломка: Поломка::Нет,
            }),
        );
        assert!(!app.is_monitoring(), "до включения проверка выключена");

        app.set_monitor(true)
            .expect_err("открытие потоков обязано упасть");

        assert!(
            !app.is_monitoring(),
            "флаг проверки не имеет права остаться включённым, когда потоки \
             так и не открылись — иначе окно покажет «идёт проверка» с \
             полосками на нуле, неотличимо от молчащего микрофона"
        );
    }

    /// Если за время проверки пришёл детект, потоки уже принадлежат записи.
    /// Погасить их по выключению проверки значило бы оборвать встречу.
    #[test]
    fn выключение_проверки_не_гасит_идущую_запись() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, Vec::new());
        app.set_monitor(true).expect("включение проверки");
        app.on_event(Event::SessionAppeared, Some(&сессия(42, "zoom.exe")))
            .expect("детект");
        app.set_monitor(false).expect("выключение проверки");
        assert!(
            app.audio.is_open(),
            "машина в Armed — микрофон обязан остаться открытым"
        );
    }

    #[test]
    fn уровень_растёт_от_громких_сэмплов_и_затухает() {
        let ж = журнал();
        let mut app = стенд(
            &ж,
            Поломка::Нет,
            vec![(vec![i16::MAX / 2], Vec::new()), (Vec::new(), Vec::new())],
        );
        assert_eq!(app.levels().mic, 0.0, "до прокачки уровня нет");
        // Захват отдаёт очередь только открытым — иначе drain вернёт пустоту.
        app.set_monitor(true).expect("включение проверки");
        app.pump_audio().expect("прокачка");
        let первый = app.levels().mic;
        assert!(первый > 0.4, "уровень: {первый}");
        app.pump_audio().expect("прокачка на тишине");
        assert!(
            app.levels().mic < первый,
            "без сигнала уровень обязан затухать"
        );
    }

    /// Дешёвая находка ревью: `i16::MIN / i16::MAX` даёт 1.0000305, за
    /// пределами документированного диапазона `Levels` (0..1). Зажим обязан
    /// стоять в самом `peak`, а не полагаться на то, что его подстрахует UI.
    #[test]
    fn peak_зажимается_к_единице_на_i16_min() {
        assert_eq!(
            peak(&[i16::MIN]),
            1.0,
            "i16::MIN/i16::MAX без зажима даёт 1.0000305"
        );
    }

    // ---- meta.json: длительность, которая переживает автоочистку --------

    #[test]
    fn elapsed_seconds_считает_целые_секунды_между_стартом_и_сейчас() {
        let started = момент();
        let now = started + chrono::Duration::seconds(90);
        assert_eq!(elapsed_seconds(started, now), 90);
    }

    #[test]
    fn elapsed_seconds_обрезает_вниз_а_не_округляет() {
        let started = момент();
        let now = started + chrono::Duration::milliseconds(1900);
        assert_eq!(elapsed_seconds(started, now), 1, "1.9 c — это «1», а не «2»");
    }

    #[test]
    fn elapsed_seconds_не_уходит_в_минус_при_переводе_часов_назад() {
        let started = момент();
        let now = started - chrono::Duration::seconds(5);
        assert_eq!(elapsed_seconds(started, now), 0);
    }

    /// Гвоздь задачи: `close_sinks` обязан позвать `write_meta` с той же
    /// основой имени, что досталась дорожкам, — иначе список записей
    /// (`group_recordings`) не сможет сопоставить файл-спутник с записью.
    #[test]
    fn close_sinks_пишет_meta_рядом_с_дорожками() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, Vec::new());
        app.on_event(Event::ManualStart, None)
            .expect("ручной старт");
        app.on_event(Event::ManualStop, None).expect("стоп");

        let записи = записано(&ж);
        let meta = записи
            .iter()
            .find(|s| s.starts_with("meta:"))
            .unwrap_or_else(|| panic!("файл-спутник не записан: {записи:?}"));
        let (base, duration) = meta
            .strip_prefix("meta:")
            .and_then(|s| s.rsplit_once(':'))
            .expect("формат «meta:основа:секунды»");
        assert!(
            base.ends_with("_manual"),
            "основа meta обязана совпадать с основой дорожек: {base}"
        );
        assert!(
            duration.parse::<u32>().is_ok(),
            "длительность не число: {duration}"
        );
    }

    /// Без единой дорожки на диске файл-спутник — сирота: `open_sinks`,
    /// провалившийся ещё на создании mic-файла, уже почистил за собой
    /// (см. его докблок), и `reset_to_idle` → `close_sinks` не имеет права
    /// оставить рядом `.meta.json`, которому нечего описывать.
    #[test]
    fn meta_не_пишется_если_ни_одна_дорожка_не_легла_на_диск() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::НеОткрывается, Vec::new());
        app.on_event(Event::ManualStart, None)
            .expect_err("создание дорожки обязано упасть");

        assert!(
            !записано(&ж).iter().any(|s| s.starts_with("meta:")),
            "файла-спутника без единой дорожки на диске быть не должно: {:?}",
            записано(&ж)
        );
    }

    /// Единственный тест здесь на реальном `WavSinks`, а не на фейке: он
    /// проверяет не факт вызова (это уже покрыто тестом выше), а то, что на
    /// диске действительно появляется читаемый `<основа>.meta.json` нужной
    /// формы, рядом с настоящим WAV.
    #[test]
    fn meta_json_реально_появляется_на_диске_рядом_с_wav() {
        let root = ScratchDir::new("meta-json");
        let mut app = App::with_backends(
            root.to_path_buf(),
            Box::new(ФейкAudio {
                журнал: журнал(),
                открыт: false,
                очередь: Vec::new(),
                выбор: Rc::new(RefCell::new(None)),
                подмена: None,
                reopen_падает: false,
                reopen_mic_падает: false,
                есть_система: true,
            }),
            Box::new(WavSinks),
        );
        app.on_event(Event::ManualStart, None)
            .expect("ручной старт");
        let (folder, base) = app
            .current_recording()
            .expect("запись обязана быть отмечена как идущая");
        app.on_event(Event::ManualStop, None).expect("стоп");

        let dir = root.join(&folder);
        assert!(
            dir.join(format!("{base}.mic.wav")).exists(),
            "дорожка микрофона обязана лежать на диске"
        );
        let meta_path = dir.join(format!("{base}.meta.json"));
        let content = std::fs::read_to_string(&meta_path)
            .unwrap_or_else(|e| panic!("{} не читается: {e}", meta_path.display()));
        assert!(
            content.starts_with(r#"{"v":1,"duration_sec":"#) && content.ends_with('}'),
            "неожиданная форма содержимого: {content}"
        );
        let число = content
            .trim_start_matches(r#"{"v":1,"duration_sec":"#)
            .split([',', '}'])
            .next()
            .unwrap_or_default();
        assert!(content.contains(r#""ended_ms":"#), "настоящая запись помнит, когда кончилась: {content}");
        assert!(
            число.parse::<u32>().is_ok(),
            "длительность не число: {content}"
        );
    }

    #[test]
    fn проверка_не_пишет_ни_в_кольцо_ни_в_файл() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, vec![(vec![100; 1000], vec![100; 1000])]);
        app.set_monitor(true).expect("включение проверки");
        app.pump_audio().expect("прокачка");
        assert_eq!(
            app.ring_mic.len(),
            0,
            "в Idle кольцо не крутится, даже когда микрофон открыт"
        );
        assert!(
            !записано(&ж).iter().any(|s| s.starts_with("create:")),
            "проверка не открывает файлов: {:?}",
            записано(&ж)
        );
    }

    // ---- выключенный микрофон: в mic-дорожку идёт тишина -----------------

    /// Гвоздь задачи: сэмплы выключенного микрофона не выбрасываются, а
    /// заменяются нулями той же длины — иначе mic-дорожка станет короче
    /// системной. Системная при этом пишется как есть.
    #[test]
    fn выключенный_микрофон_пишет_тишину_той_же_длины() {
        let ж = журнал();
        let mut app = стенд(
            &ж,
            Поломка::Нет,
            vec![
                // Выбрасывается на ручном старте как звук до нажатия.
                (vec![100; 10], vec![100; 10]),
                (vec![100; 1000], vec![100; 1000]),
                (vec![100; 1600], vec![100; 1600]),
            ],
        );
        app.on_event(Event::ManualStart, None).expect("ручной старт");
        app.pump_audio().expect("прокачка с включённым микрофоном");
        assert!(app.set_mic_muted(true), "в записи выключение применяется");
        app.pump_audio().expect("прокачка с выключенным микрофоном");
        assert!(
            app.levels().mic > 0.0,
            "уровень считается по настоящему звуку: им на macOS гейтится конец встречи"
        );
        app.on_event(Event::ManualStop, None).expect("стоп");

        let записи = записано(&ж);
        assert!(записи.contains(&"write:mic:1000".to_string()), "{записи:?}");
        assert!(записи.contains(&"write:mic:1600:тишина".to_string()), "{записи:?}");
        assert!(
            записи.contains(&"write:system:1600".to_string()),
            "системная дорожка пишется как есть: {записи:?}"
        );
        assert!(
            записи.contains(&"meta-muted:1".to_string()),
            "0.1 с тишины — это «выключался», а не ноль: {записи:?}"
        );
    }

    /// Заговорил при выключенном микрофоне — `App` один раз отдаёт вопрос;
    /// включил микрофон — вопроса больше нет.
    #[test]
    fn речь_при_выключенном_микрофоне_даёт_один_вопрос() {
        let кусок = |a: i16| -> (Vec<i16>, Vec<i16>) {
            ((0..3200).map(|i| if i % 2 == 0 { a } else { -a }).collect(), vec![0; 3200])
        };
        // Выброшенный на старте кусок, 3 с фона (−40 дБ), 2 с голоса (−20 дБ).
        let mut звук = vec![кусок(1)];
        звук.extend(std::iter::repeat_n(кусок(328), 15));
        звук.extend(std::iter::repeat_n(кусок(3277), 10));
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, звук);
        app.on_event(Event::ManualStart, None).expect("ручной старт");
        app.set_mic_muted(true);

        let mut вопросов = 0;
        for _ in 0..25 {
            app.pump_audio().expect("прокачка");
            if app.take_unmute_question() {
                вопросов += 1;
            }
        }
        assert_eq!(вопросов, 1, "спросить один раз, а не на каждом тике");
        assert!(
            записано(&ж).iter().filter(|s| s.starts_with("write:mic:")).all(|s| s.ends_with(":тишина")),
            "голос выключенного микрофона в файл не попал: {:?}",
            записано(&ж)
        );

        app.set_mic_muted(false);
        assert!(!app.take_unmute_question(), "включённому микрофону спрашивать нечего");
    }

    #[test]
    fn вне_записи_микрофон_не_выключается() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, Vec::new());
        assert!(!app.set_mic_muted(true), "в Idle выключать нечего");
        assert!(!app.is_mic_muted());

        app.on_event(Event::SessionAppeared, None).expect("детект");
        assert!(
            !app.set_mic_muted(true),
            "в Armed кольцо уже набрано с голосом — выключение там обещало бы неправду"
        );
        assert!(!app.is_mic_muted());
    }

    /// Флаг не переживает запись: забытое выключение не имеет права съесть
    /// голос в следующей встрече.
    #[test]
    fn следующая_запись_начинается_с_включённым_микрофоном() {
        let ж = журнал();
        let mut app = стенд(&ж, Поломка::Нет, Vec::new());
        app.on_event(Event::ManualStart, None).expect("первый старт");
        app.set_mic_muted(true);
        app.on_event(Event::ManualStop, None).expect("первый стоп");
        assert!(!app.is_mic_muted(), "после записи флаг снят");

        app.on_event(Event::ManualStart, None).expect("второй старт");
        assert!(!app.is_mic_muted(), "новая запись — с включённым микрофоном");
        app.on_event(Event::ManualStop, None).expect("второй стоп");
        assert!(
            !записано(&ж).iter().any(|s| s.starts_with("meta-muted:")),
            "первая запись выключала микрофон на ноль сэмплов, вторая не выключала вовсе: {:?}",
            записано(&ж)
        );
    }

    #[test]
    fn секунды_тишины_округляются_вверх() {
        assert_eq!(muted_seconds(0), 0);
        assert_eq!(muted_seconds(1), 1);
        assert_eq!(muted_seconds(SAMPLE_RATE as u64), 1);
        assert_eq!(muted_seconds(SAMPLE_RATE as u64 + 1), 2);
    }

    /// То же на настоящих WAV: в файле микрофона на месте выключения лежат
    /// нули, обе дорожки одной длины, файл-спутник знает о выключении.
    #[test]
    fn выключенный_микрофон_на_диске_это_нули_и_дорожки_одной_длины() {
        let root = ScratchDir::new("mute-wav");
        let mut app = App::with_backends(
            root.to_path_buf(),
            Box::new(ФейкAudio {
                журнал: журнал(),
                открыт: false,
                очередь: vec![
                    (vec![7; 10], vec![7; 10]),
                    (vec![100; 1000], vec![200; 1000]),
                    (vec![100; 1600], vec![200; 1600]),
                    (vec![100; 400], vec![200; 400]),
                ],
                выбор: Rc::new(RefCell::new(None)),
                подмена: None,
                reopen_падает: false,
                reopen_mic_падает: false,
                есть_система: true,
            }),
            Box::new(WavSinks),
        );
        app.on_event(Event::ManualStart, None).expect("ручной старт");
        let (folder, base) = app.current_recording().expect("запись идёт");
        app.pump_audio().expect("включённый микрофон");
        app.set_mic_muted(true);
        app.pump_audio().expect("выключенный микрофон");
        app.set_mic_muted(false);
        app.pump_audio().expect("снова включённый");
        app.on_event(Event::ManualStop, None).expect("стоп");

        let dir = root.join(&folder);
        let читать = |дорожка: &str| -> Vec<i16> {
            hound::WavReader::open(dir.join(format!("{base}.{дорожка}.wav")))
                .expect("дорожка читается")
                .samples::<i16>()
                .map(|s| s.expect("сэмпл"))
                .collect()
        };
        let mic = читать("mic");
        let sys = читать("system");
        assert_eq!(mic.len(), sys.len(), "дорожки не разъехались");
        assert_eq!(mic.len(), 3000);
        assert!(mic[..1000].iter().all(|s| *s == 100));
        assert!(mic[1000..2600].iter().all(|s| *s == 0), "на месте выключения — тишина");
        assert!(mic[2600..].iter().all(|s| *s == 100), "после включения — снова голос");
        assert!(sys.iter().all(|s| *s == 200), "системная дорожка не тронута");
        let meta = std::fs::read_to_string(dir.join(format!("{base}.meta.json"))).expect("meta");
        assert!(meta.contains(r#""mic_muted_sec":1"#), "{meta}");
    }

    #[test]
    fn meta_json_с_выключенным_микрофоном_несёт_его_секунды() {
        let dir = ScratchDir::new("meta-muted");
        WavSinks.write_meta(&dir, "встреча", 600, 42, 0);
        WavSinks.write_meta(&dir, "обычная", 600, 0, 0);
        assert_eq!(
            std::fs::read_to_string(dir.join("встреча.meta.json")).expect("meta с выключением"),
            r#"{"v":1,"duration_sec":600,"mic_muted_sec":42}"#
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("обычная.meta.json")).expect("обычная meta"),
            r#"{"v":1,"duration_sec":600}"#,
            "без выключения формат прежний"
        );
    }

    #[test]
    fn meta_json_помнит_конец_записи() {
        let dir = ScratchDir::new("meta-ended");
        WavSinks.write_meta(&dir, "встреча", 600, 42, 1_764_000_000_123);
        assert_eq!(
            std::fs::read_to_string(dir.join("встреча.meta.json")).expect("meta"),
            r#"{"v":1,"duration_sec":600,"mic_muted_sec":42,"ended_ms":1764000000123}"#
        );
    }
}
