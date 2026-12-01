//! Расшифровка звонка Google Meet кусками, пока он идёт.
//!
//! Целиком после встречи шлюз считает запись примерно вдвое быстрее её
//! длины, плюс загрузка: часовой звонок ждал бы расшифровку около 25 минут.
//! Здесь каждые ~10 минут кусок обеих дорожек уходит на шлюз прямо во время
//! звонка, и после конца остаётся досчитать только хвост (`run_transcription`
//! в `main.rs` берёт готовые куски через [`LiveParts::take`]).
//!
//! Только для Google Meet и только пока расширение присылает состояние
//! звонка. Шлюз различает голоса внутри одной задачи, и `SPEAKER_00` в двух
//! кусках — разные люди. В Meet это не важно: имена ставятся по подсветке
//! говорящего, в каждом куске отдельно (поэтому голосам приписывается номер
//! куска, см. [`shift`]). В Zoom, Slack и Teams имён нет, номера голосов там
//! единственное, что различает собеседников, и такие звонки расшифровываются
//! целиком, как раньше.
//!
//! Кусок режется в паузе обеих дорожек ([`quiet_point`]), иначе слово на
//! стыке распалось бы надвое. Любая неудача куска выключает нарезку для этой
//! записи: после конца она уходит на шлюз целиком, хуже прежнего не бывает.
//!
//! Включается в настройках (`Config::live_meet`), по умолчанию выключено:
//! звук уходит на сервер раньше, чем человек попросил расшифровку. И только
//! у подтверждённой записи: пока висит вопрос «Записать?», `current_recording`
//! пуст и файлов дорожек нет.

use crate::config::Config;
use crate::status::Status;
use crate::transcribe::{self, Label, Mode, TrackResult};
use meeting_recorder::storage::SAMPLE_RATE;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Manager};

const SR: u64 = SAMPLE_RATE as u64;

/// Длина куска. Шлюз тратит около 50 с на любую задачу плюс ~0,14 с на
/// секунду звука: десятиминутный кусок обеих дорожек считается ~4,5 минуты и
/// успевает до следующего. Короче — накладные расходы съели бы шлюз, длиннее
/// — дольше ждать хвост после конца встречи.
pub const CHUNK_SEC: u64 = 600;

/// Пауза ищется в окне ±30 с вокруг десятой минуты: в живом разговоре
/// полсекунды тишины в обеих дорожках за минуту находятся всегда.
const SEARCH_SEC: u64 = 30;

/// Кадр, по которому ищется пауза, — 100 мс.
const FRAME: usize = SAMPLE_RATE as usize / 10;

/// Как часто смотреть, не пора ли резать.
const POLL: Duration = Duration::from_secs(10);

/// Где искать разрез, если прошлый был на `cut`, а записано `recorded`
/// сэмплов. `None` — запись ещё не дошла до конца окна поиска.
pub fn cut_window(cut: u64, recorded: u64) -> Option<(u64, u64)> {
    let from = cut + (CHUNK_SEC - SEARCH_SEC) * SR;
    let to = cut + (CHUNK_SEC + SEARCH_SEC) * SR;
    (recorded >= to).then_some((from, to))
}

/// Самое тихое место окна: середина кадра, где громче из двух дорожек тише
/// всего. Громкость — среднее по модулю. Обе дорожки, потому что пауза одного
/// говорящего посреди речи другого — не пауза.
pub fn quiet_point(mic: &[i16], sys: &[i16]) -> usize {
    let n = mic.len().min(sys.len());
    let loud = |s: &[i16]| s.iter().map(|&x| u64::from(x.unsigned_abs())).sum::<u64>();
    let frames = n / FRAME;
    if frames == 0 {
        return n / 2;
    }
    let best = (0..frames)
        .min_by_key(|&f| {
            let r = f * FRAME..(f + 1) * FRAME;
            loud(&mic[r.clone()]).max(loud(&sys[r]))
        })
        .unwrap_or(0);
    best * FRAME + FRAME / 2
}

/// Где в файле начинается звук: смещение данных куска `data`. Перед ним
/// бывают и другие куски (`LIST`, `fact`), поэтому идём по заголовку, а не
/// берём 44 на веру. Длина самого `data` не читается: пока запись идёт,
/// hound пишет туда ноль и обновляет только на финализации.
pub fn wav_data_offset(header: &[u8]) -> Option<u64> {
    if header.len() < 12 || &header[0..4] != b"RIFF" || &header[8..12] != b"WAVE" {
        return None;
    }
    let mut i = 12usize;
    while i + 8 <= header.len() {
        let id = &header[i..i + 4];
        let size = u32::from_le_bytes(header[i + 4..i + 8].try_into().ok()?) as usize;
        if id == b"data" {
            return Some((i + 8) as u64);
        }
        i += 8 + size + (size & 1);
    }
    None
}

fn data_offset(file: &mut std::fs::File) -> std::io::Result<u64> {
    let mut header = Vec::with_capacity(4096);
    file.by_ref().take(4096).read_to_end(&mut header)?;
    wav_data_offset(&header)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "нет куска data в заголовке WAV"))
}

/// Сэмплы `[from, to)` дорожки, которая, возможно, ещё пишется. Чего на диске
/// пока нет, того и не будет в ответе.
pub fn read_samples(path: &Path, from: u64, to: u64) -> std::io::Result<Vec<i16>> {
    let mut file = std::fs::File::open(path)?;
    let offset = data_offset(&mut file)?;
    file.seek(SeekFrom::Start(offset + from * 2))?;
    let mut bytes = Vec::new();
    file.take(to.saturating_sub(from).saturating_mul(2)).read_to_end(&mut bytes)?;
    Ok(bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect())
}

/// Сколько сэмплов дорожки уже на диске.
pub fn recorded_samples(path: &Path) -> std::io::Result<u64> {
    let mut file = std::fs::File::open(path)?;
    let offset = data_offset(&mut file)?;
    Ok(file.metadata()?.len().saturating_sub(offset) / 2)
}

fn write_wav(path: &Path, samples: &[i16]) -> Result<(), hound::Error> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(path, spec)?;
    for &s in samples {
        w.write_sample(s)?;
    }
    w.finalize()
}

/// Отрезок `[from, to)` дорожки — во временный файл для шлюза. `None` — в
/// отрезке ничего нет.
pub fn cut_to_file(path: &Path, from: u64, to: u64, name: &str) -> std::io::Result<Option<PathBuf>> {
    let samples = read_samples(path, from, to)?;
    if samples.is_empty() {
        return Ok(None);
    }
    let dir = std::env::temp_dir().join("meetrec-live");
    std::fs::create_dir_all(&dir)?;
    let out = dir.join(name);
    write_wav(&out, &samples).map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(Some(out))
}

/// Результат куска — на его место в записи. Голоса получают номер куска:
/// `SPEAKER_00` второго куска не тот же человек, что `SPEAKER_00` первого, и
/// склеивать их в один голос нельзя (по голосу целиком ставятся имена из Meet).
pub fn shift(part: TrackResult, offset_sec: f64, n: usize) -> TrackResult {
    let segments = part
        .segments
        .into_iter()
        .map(|mut s| {
            s.start += offset_sec;
            s.end = s.end.map(|e| e + offset_sec);
            s.speaker = s.speaker.map(|sp| format!("{n}:{sp}"));
            s
        })
        .collect();
    TrackResult { segments, text: part.text }
}

/// Дописать кусок к уже готовым.
pub fn append(acc: &mut TrackResult, part: TrackResult) {
    acc.segments.extend(part.segments);
    let text = part.text.trim();
    if !text.is_empty() {
        if !acc.text.is_empty() {
            acc.text.push(' ');
        }
        acc.text.push_str(text);
    }
}

/// Годится ли результат куска: текст без сегментов (диаризация не
/// уместилась) не встаёт ни на какое время, и при склейке пропал бы.
pub fn usable(part: &TrackResult) -> bool {
    !part.segments.is_empty() || part.text.trim().is_empty()
}

type Key = (Option<String>, String);

/// Что уже расшифровано у одной записи.
#[derive(Debug, Default)]
pub struct Parts {
    /// До какого сэмпла дорожки расшифрованы.
    pub cut: u64,
    /// Сколько кусков готово.
    pub chunks: usize,
    /// Кусок не удался: нарезка для записи выключена, после конца — целиком.
    pub broken: bool,
    pub mic: TrackResult,
    pub sys: TrackResult,
}

/// Куски записей, которые идут сейчас или только что кончились.
#[derive(Default)]
pub struct LiveParts(Mutex<HashMap<Key, Parts>>);

impl LiveParts {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Key, Parts>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Забрать куски записи. Один раз: повторная расшифровка той же записи
    /// идёт целиком.
    pub fn take(&self, folder: &Option<String>, base: &str) -> Option<Parts> {
        self.lock().remove(&(folder.clone(), base.to_string()))
    }

    fn state(&self, key: &Key) -> Option<(u64, usize, bool)> {
        self.lock().get(key).map(|p| (p.cut, p.chunks, p.broken))
    }

    fn begin(&self, key: &Key) {
        self.lock().entry(key.clone()).or_default();
    }

    /// Дописать кусок `[from, to)`. Не дописывает, если куски уже забрала
    /// расшифровка (человек нажал «Расшифровать», пока кусок считался): её
    /// хвост и так начался с `from`.
    fn add(&self, key: &Key, from: u64, to: u64, mic: TrackResult, sys: TrackResult) -> bool {
        let mut map = self.lock();
        let Some(p) = map.get_mut(key).filter(|p| p.cut == from && !p.broken) else {
            return false;
        };
        let n = p.chunks + 1;
        let offset = from as f64 / SR as f64;
        append(&mut p.mic, shift(mic, offset, n));
        append(&mut p.sys, shift(sys, offset, n));
        p.cut = to;
        p.chunks = n;
        true
    }

    fn break_off(&self, key: &Key) {
        if let Some(p) = self.lock().get_mut(key) {
            p.broken = true;
        }
    }

    fn contains(&self, key: &Key) -> bool {
        self.lock().contains_key(key)
    }
}

fn dir_of(key: &Key) -> PathBuf {
    match &key.0 {
        Some(f) => crate::recordings_root().join(f),
        None => crate::recordings_root(),
    }
}

fn meet_call_now() -> bool {
    crate::meet_names::events_dir()
        .is_some_and(|d| crate::meet_names::call_in_progress(&d, chrono::Local::now().timestamp_millis()))
}

/// Следит за идущей записью: режет куски, пока идёт звонок Meet, а по концу
/// записи ставит её на расшифровку, если хоть один кусок уже ушёл.
pub fn spawn_worker(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut active: Option<Key> = None;
        loop {
            tokio::time::sleep(POLL).await;
            let now = app
                .state::<Status>()
                .snapshot()
                .current_recording
                .map(|c| (Some(c.folder), c.base));
            if active != now {
                if let Some(ended) = active.take() {
                    finish(&app, ended).await;
                }
                active = now;
            }
            if let Some(key) = &active {
                step(&app, key).await;
            }
        }
    });
}

/// Отрезать и расшифровать следующий кусок, если пора.
async fn step(app: &AppHandle, key: &Key) {
    let parts = app.state::<LiveParts>();
    let (cut, chunks, broken) = parts.state(key).unwrap_or((0, 0, false));
    if broken {
        return;
    }
    let dir = dir_of(key);
    let base = &key.1;
    let mic_path = dir.join(format!("{base}.mic.wav"));
    let sys_path = dir.join(format!("{base}.system.wav"));
    let (Ok(mic_len), Ok(sys_len)) = (recorded_samples(&mic_path), recorded_samples(&sys_path)) else {
        return;
    };
    let Some((from, to)) = cut_window(cut, mic_len.min(sys_len)) else {
        return;
    };
    // Расширение молчит — не режем: без имён из Meet нарезка путает голоса.
    // Звонок мог только что кончиться; тогда запись скоро остановится, и
    // остаток уйдёт хвостом.
    if !meet_call_now() {
        return;
    }
    let cfg = Config::load(app);
    if cfg.live_meet != Some(true) {
        return;
    }
    let mode = transcribe::effective_mode(cfg.transcribe_mode.as_deref(), cfg.transcribe_server.as_deref());
    if mode == Mode::Local {
        return;
    }
    let Ok((url, api_key)) = crate::параметры_сервера(mode, cfg.stt_gateway_url, cfg.stt_api_key) else {
        return;
    };
    parts.begin(key);
    let n = chunks + 1;
    match chunk(mode, &url, &api_key, &mic_path, &sys_path, cut, from, to, base, n).await {
        Ok((at, mic, sys)) => {
            if parts.add(key, cut, at, mic, sys) {
                log::info!("{base}: кусок {n} до {} с расшифрован по ходу записи", at / SR);
            }
        }
        Err(e) => {
            log::warn!("{base}: кусок {n} не расшифровался ({e}), запись уйдёт целиком после конца");
            parts.break_off(key);
        }
    }
}

/// Один кусок: найти паузу, вырезать обе дорожки, расшифровать по очереди.
#[allow(clippy::too_many_arguments)]
async fn chunk(
    mode: Mode,
    url: &str,
    key: &str,
    mic_path: &Path,
    sys_path: &Path,
    cut: u64,
    from: u64,
    to: u64,
    base: &str,
    n: usize,
) -> Result<(u64, TrackResult, TrackResult), String> {
    let window_mic = read_samples(mic_path, from, to).map_err(|e| e.to_string())?;
    let window_sys = read_samples(sys_path, from, to).map_err(|e| e.to_string())?;
    let at = from + quiet_point(&window_mic, &window_sys) as u64;
    let client = reqwest::Client::builder().build().map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for (path, label, track) in [(mic_path, Label::Owner, "mic"), (sys_path, Label::Others, "system")] {
        let file = cut_to_file(path, cut, at, &format!("{base}.{n}.{track}.wav"))
            .map_err(|e| e.to_string())?
            .ok_or("пустой кусок")?;
        let res = transcribe::transcribe_track(mode, &client, url, key, &file, label, |_| {}).await;
        let _ = std::fs::remove_file(&file);
        let res = res.map_err(|e| e.to_string())?;
        if !usable(&res) {
            return Err("шлюз вернул текст без времени".into());
        }
        out.push(res);
    }
    let sys = out.pop().unwrap_or_default();
    let mic = out.pop().unwrap_or_default();
    Ok((at, mic, sys))
}

/// Запись кончилась. Если куски уже уходили на шлюз — сразу досчитать
/// остальное: звук и так на шлюзе, а ждать расшифровку и есть то, от чего
/// нарезка избавляет. Нет кусков — как раньше, расшифровка по кнопке.
async fn finish(app: &AppHandle, key: Key) {
    let parts = app.state::<LiveParts>();
    if !parts.contains(&key) {
        return;
    }
    let dir = dir_of(&key);
    let base = &key.1;
    // `.meta.json` пишется при закрытии дорожек: до него WAV ещё не дописан.
    let meta = dir.join(format!("{base}.meta.json"));
    for _ in 0..30 {
        if meta.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    if !dir.join(format!("{base}.mic.wav")).exists() || !dir.join(format!("{base}.system.wav")).exists() {
        parts.take(&key.0, base);
        return;
    }
    if let Err(e) = crate::поставить_на_расшифровку(app, key.0.clone(), key.1.clone()) {
        log::warn!("{base}: не удалось поставить на расшифровку после записи: {e}");
        parts.take(&key.0, base);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcribe::Segment;

    fn tmp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("meetrec-live-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    fn write(path: &Path, samples: &[i16]) {
        write_wav(path, samples).unwrap();
    }

    #[test]
    fn кусок_режется_только_когда_записан_запас_за_десятой_минутой() {
        assert_eq!(cut_window(0, 629 * SR), None);
        assert_eq!(cut_window(0, 630 * SR), Some((570 * SR, 630 * SR)));
        assert_eq!(cut_window(600 * SR, 1300 * SR), Some((1170 * SR, 1230 * SR)));
    }

    #[test]
    fn разрез_в_паузе_обеих_дорожек() {
        let mut mic = vec![3000i16; FRAME * 10];
        let mut sys = vec![3000i16; FRAME * 10];
        // Кадр 3: молчит только микрофон, собеседник говорит — не пауза.
        mic[FRAME * 3..FRAME * 4].fill(0);
        // Кадр 7: молчат оба.
        mic[FRAME * 7..FRAME * 8].fill(5);
        sys[FRAME * 7..FRAME * 8].fill(-5);
        assert_eq!(quiet_point(&mic, &sys), FRAME * 7 + FRAME / 2);
    }

    #[test]
    fn начало_звука_ищется_по_заголовку() {
        let p = tmp("hdr.wav");
        write(&p, &[1, 2, 3]);
        let bytes = std::fs::read(&p).unwrap();
        assert_eq!(wav_data_offset(&bytes), Some(44));
        // Перед data бывает свой кусок (LIST у некоторых писателей).
        let mut с_list = bytes[..36].to_vec();
        с_list.extend_from_slice(b"LIST\x04\x00\x00\x00abcd");
        с_list.extend_from_slice(&bytes[36..]);
        assert_eq!(wav_data_offset(&с_list), Some(56));
        assert_eq!(wav_data_offset(b"RIFF\x00\x00"), None);
    }

    #[test]
    fn отрезок_дорожки_читается_по_сэмплам() {
        let p = tmp("read.wav");
        write(&p, &(0..100).collect::<Vec<i16>>());
        assert_eq!(recorded_samples(&p).unwrap(), 100);
        assert_eq!(read_samples(&p, 10, 15).unwrap(), [10, 11, 12, 13, 14]);
        assert_eq!(read_samples(&p, 98, 200).unwrap(), [98, 99], "хвоста ещё нет — сколько есть");
    }

    #[test]
    fn дорожка_читается_пока_пишется() {
        let p = tmp("growing.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(&p, spec).unwrap();
        (0..50i16).for_each(|s| w.write_sample(s).unwrap());
        w.flush().unwrap();
        assert_eq!(recorded_samples(&p).unwrap(), 50);
        assert_eq!(read_samples(&p, 45, u64::MAX).unwrap(), [45, 46, 47, 48, 49]);
        w.finalize().unwrap();
    }

    fn seg(start: f64, end: Option<f64>, speaker: Option<&str>, text: &str) -> Segment {
        Segment {
            start,
            label: Label::Others,
            text: text.to_string(),
            speaker: speaker.map(str::to_string),
            end,
            name: None,
        }
    }

    #[test]
    fn кусок_встаёт_на_своё_время_а_голоса_не_смешиваются_с_другими_кусками() {
        let part = TrackResult {
            segments: vec![seg(1.0, Some(2.5), Some("SPEAKER_00"), "привет"), seg(3.0, None, None, "пока")],
            text: "привет пока".to_string(),
        };
        let s = shift(part, 600.0, 2);
        assert_eq!(s.segments[0].start, 601.0);
        assert_eq!(s.segments[0].end, Some(602.5));
        assert_eq!(s.segments[0].speaker.as_deref(), Some("2:SPEAKER_00"));
        assert_eq!(s.segments[1].start, 603.0);
        assert_eq!(s.segments[1].end, None);
        assert_eq!(s.segments[1].speaker, None);
        assert_eq!(s.text, "привет пока");
    }

    #[test]
    fn куски_складываются_по_порядку() {
        let mut acc = TrackResult::default();
        append(&mut acc, TrackResult { segments: vec![seg(0.0, None, None, "раз")], text: " раз".into() });
        append(&mut acc, TrackResult { segments: vec![seg(600.0, None, None, "два")], text: " два".into() });
        assert_eq!(acc.segments.len(), 2);
        assert_eq!(acc.text, "раз два");
    }

    fn one(text: &str) -> TrackResult {
        TrackResult { segments: vec![seg(0.0, None, Some("SPEAKER_00"), text)], text: text.into() }
    }

    #[test]
    fn куски_копятся_и_забираются_один_раз() {
        let lp = LiveParts::default();
        let key = (Some("2026-12".to_string()), "rec".to_string());
        lp.begin(&key);
        assert!(lp.add(&key, 0, 600 * SR, one("а"), one("б")));
        assert!(lp.add(&key, 600 * SR, 1200 * SR, one("в"), one("г")));
        let p = lp.take(&key.0, &key.1).unwrap();
        assert_eq!((p.cut, p.chunks), (1200 * SR, 2));
        assert_eq!(p.sys.segments[1].start, 600.0);
        assert_eq!(p.sys.segments[1].speaker.as_deref(), Some("2:SPEAKER_00"));
        assert!(lp.take(&key.0, &key.1).is_none());
    }

    #[test]
    fn кусок_после_того_как_расшифровку_забрали_не_дописывается() {
        let lp = LiveParts::default();
        let key = (None, "rec".to_string());
        lp.begin(&key);
        lp.take(&key.0, &key.1);
        assert!(!lp.add(&key, 0, 600 * SR, one("а"), one("б")));
        assert!(!lp.contains(&key));
    }

    #[test]
    fn неудачный_кусок_выключает_нарезку() {
        let lp = LiveParts::default();
        let key = (None, "rec".to_string());
        lp.begin(&key);
        lp.break_off(&key);
        assert!(!lp.add(&key, 0, 600 * SR, one("а"), one("б")));
        assert_eq!(lp.state(&key), Some((0, 0, true)));
    }

    /// Настоящая запись через настоящий шлюз: первый кусок по правилам
    /// нарезки, хвост — как в `run_transcription`, затем то же, что после
    /// целой расшифровки. Ключ и адрес — из конфига приложения.
    /// `MEETREC_LIVE_BASE=~/Recordings/2026-11/2026-11-30_16-30_manual MEETREC_LIVE_OUT=out.md
    /// cargo test -- --ignored куски_настоящей_записи --nocapture`
    #[tokio::test]
    #[ignore]
    async fn куски_настоящей_записи() {
        let base = std::env::var("MEETREC_LIVE_BASE").unwrap();
        let mic_path = PathBuf::from(format!("{base}.mic.wav"));
        let sys_path = PathBuf::from(format!("{base}.system.wav"));
        let home = std::env::var("HOME").unwrap();
        let cfg: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(format!("{home}/Library/Application Support/net.meetrec.app/config.json")).unwrap(),
        )
        .unwrap();
        let url = cfg["stt_gateway_url"].as_str().unwrap().trim_end_matches('/').to_string();
        let key = cfg["stt_api_key"].as_str().unwrap().to_string();
        let total = recorded_samples(&mic_path).unwrap().min(recorded_samples(&sys_path).unwrap());
        let (from, to) = cut_window(0, total).expect("запись короче 10,5 минуты");
        let (at, mic1, sys1) = chunk(Mode::Gateway, &url, &key, &mic_path, &sys_path, 0, from, to, "test", 1).await.unwrap();
        println!("разрез на {:.1} с", at as f64 / SR as f64);
        let client = reqwest::Client::new();
        let mut tracks = Vec::new();
        for (path, label, first) in [(&mic_path, Label::Owner, mic1), (&sys_path, Label::Others, sys1)] {
            let mut done = shift(first, 0.0, 1);
            let tail = cut_to_file(path, at, u64::MAX, "test.tail.wav").unwrap().unwrap();
            let t = transcribe::transcribe_track(Mode::Gateway, &client, &url, &key, &tail, label, |_| {}).await.unwrap();
            let _ = std::fs::remove_file(&tail);
            assert!(usable(&t));
            append(&mut done, shift(t, at as f64 / SR as f64, 2));
            tracks.push(done);
        }
        let mut sys = tracks.pop().unwrap();
        let mut mic = tracks.pop().unwrap();
        let named = crate::meet_names::name_others(&PathBuf::from(format!("{base}.meta.json")), &sys_path, &mut sys);
        let echo = crate::echo::drop_echo(&mut mic, &sys);
        println!("имена у {named:?} реплик, повторов убрано {echo}");
        std::fs::write(std::env::var("MEETREC_LIVE_OUT").unwrap(), crate::transcribe::merge_markdown(&mic, &sys)).unwrap();
    }

    #[test]
    fn текст_без_времени_не_годится_для_склейки() {
        assert!(usable(&one("а")));
        assert!(usable(&TrackResult::default()));
        assert!(!usable(&TrackResult { segments: vec![], text: "сплошной текст".into() }));
    }
}
