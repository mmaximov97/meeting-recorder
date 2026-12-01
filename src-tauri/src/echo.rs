//! Чужая речь в дорожке микрофона.
//!
//! Без наушников собеседники звучат из динамиков, и микрофон слышит их вместе
//! с владельцем. На MacBook это почти та же громкость, что и голос рядом с
//! ноутбуком. Шлюз честно расшифровывает услышанное, и в расшифровке
//! появляются реплики «Вы» со словами собеседника: обычно в те же секунды, что
//! и у него, только чуть иначе разобранные.
//!
//! Отличить такой повтор просто: свой голос владельца в дорожку собеседников
//! не попадает никогда (звонилка не возвращает человеку его же голос), а
//! повтор совпадает с ней по тексту и по времени. Реплика микрофона, у которой
//! большая часть пар соседних слов встречается у собеседников рядом по
//! времени, — повтор и из расшифровки убирается. Пары, а не отдельные слова:
//! «да», «это», «сегодня» есть в любой беседе, а «valid concern» или
//! «тег-дизайн готов» совпадают только у повтора.
//!
//! В наушниках повторов нет, и правило ничего не убирает.

use crate::transcribe::{Segment, TrackResult};
use std::collections::HashSet;

/// Насколько далеко по времени от реплики микрофона искать её у собеседников.
///
/// Повтор звучит в те же секунды, но границы реплик у двух дорожек свои: одна
/// реплика микрофона может накрыть конец одной реплики собеседника и начало
/// следующей. Окно с запасом в обе стороны.
const WINDOW_SEC: f64 = 10.0;

/// Доля пар соседних слов реплики, найденных у собеседников, с которой
/// реплика считается повтором.
const SHARE: f64 = 0.5;

/// Короче стольких слов пар слишком мало для доли. Тогда повтор — только если
/// вся реплика целиком, слово в слово, есть у собеседников в окне.
const SHORT_WORDS: usize = 3;

/// Длина реплики без `end` от шлюза: до начала следующей на той же дорожке, у
/// последней — столько.
const LAST_SEGMENT_SEC: f64 = 5.0;

/// Убрать из дорожки микрофона повторы речи собеседников. Возвращает, сколько
/// реплик убрано.
///
/// Без сегментов у любой из дорожек сравнивать нечего: диаризация не
/// уместилась, текст идёт одним блоком без времени, и он остаётся как есть.
pub fn drop_echo(mic: &mut TrackResult, system: &TrackResult) -> usize {
    if mic.segments.is_empty() || system.segments.is_empty() {
        return 0;
    }
    let others: Vec<(f64, f64, Vec<String>)> = system
        .segments
        .iter()
        .zip(ends(&system.segments))
        .map(|(s, end)| (s.start, end, words(&s.text)))
        .collect();
    let mic_ends = ends(&mic.segments);
    let echo: Vec<bool> = mic
        .segments
        .iter()
        .zip(mic_ends)
        .map(|(s, end)| {
            let nearby: Vec<&str> = others
                .iter()
                .filter(|(start, other_end, _)| *start <= end + WINDOW_SEC && *other_end >= s.start - WINDOW_SEC)
                .flat_map(|(_, _, w)| w.iter().map(String::as_str))
                .collect();
            is_echo(&words(&s.text), &nearby)
        })
        .collect();
    let before = mic.segments.len();
    let mut flags = echo.into_iter();
    mic.segments.retain(|_| !flags.next().unwrap_or(false));
    let dropped = before - mic.segments.len();
    // Сплошной текст без сегментов `merge_markdown` пишет хвостовым блоком.
    // Если убраны все реплики, он вывел бы весь повтор обратно.
    if mic.segments.is_empty() {
        mic.text.clear();
    }
    dropped
}

fn is_echo(own: &[String], nearby: &[&str]) -> bool {
    if own.is_empty() {
        return false;
    }
    if own.len() < SHORT_WORDS {
        return nearby.windows(own.len()).any(|w| w.iter().zip(own).all(|(a, b)| *a == b));
    }
    let pairs: HashSet<(&str, &str)> = nearby.windows(2).map(|w| (w[0], w[1])).collect();
    let found = own.windows(2).filter(|w| pairs.contains(&(w[0].as_str(), w[1].as_str()))).count();
    found as f64 >= SHARE * (own.len() - 1) as f64
}

/// Конец каждой реплики: свой от шлюза, иначе начало следующей.
fn ends(segments: &[Segment]) -> Vec<f64> {
    segments
        .iter()
        .enumerate()
        .map(|(i, s)| {
            s.end.unwrap_or_else(|| segments.get(i + 1).map_or(s.start + LAST_SEGMENT_SEC, |n| n.start))
        })
        .collect()
}

/// Слова без регистра и знаков: «Valid concern.» и «valid concern» — одно и то же.
fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace('ё', "е")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcribe::Label;

    fn seg(label: Label, start: f64, end: f64, text: &str) -> Segment {
        Segment { start, label, text: text.to_string(), speaker: None, end: Some(end), name: None }
    }

    fn track(segments: Vec<Segment>) -> TrackResult {
        let text = segments.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join(" ");
        TrackResult { segments, text }
    }

    fn mic(segments: &[(f64, f64, &str)]) -> TrackResult {
        track(segments.iter().map(|(a, b, t)| seg(Label::Owner, *a, *b, t)).collect())
    }

    fn others(segments: &[(f64, f64, &str)]) -> TrackResult {
        track(segments.iter().map(|(a, b, t)| seg(Label::Others, *a, *b, t)).collect())
    }

    fn texts(t: &TrackResult) -> Vec<&str> {
        t.segments.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn повтор_из_динамиков_убирается() {
        let sys = others(&[(55.0, 84.0, "if you have time to react because I think it's a valid concern. But pretty much finalized the tag design.")]);
        let mut m = mic(&[(55.0, 84.0, "once input if you have time react because i think it's a valid concern but pretty much finalize the tag design")]);
        assert_eq!(drop_echo(&mut m, &sys), 1);
        assert!(m.segments.is_empty());
        assert!(m.text.is_empty(), "иначе повтор вернётся хвостовым блоком");
    }

    #[test]
    fn своя_реплика_на_ту_же_тему_остаётся() {
        let sys = others(&[(100.0, 110.0, "Да, это вопрос довольно правильный, давайте обсудим это сегодня после созвона.")]);
        let mut m = mic(&[(111.0, 118.0, "Да, я сегодня посмотрю это и напишу в чат, что думаю.")]);
        assert_eq!(drop_echo(&mut m, &sys), 0);
        assert_eq!(texts(&m), ["Да, я сегодня посмотрю это и напишу в чат, что думаю."]);
    }

    #[test]
    fn повтор_далеко_по_времени_не_считается_повтором() {
        let sys = others(&[(10.0, 20.0, "we will move this ticket to done today")]);
        let mut m = mic(&[(300.0, 305.0, "we will move this ticket to done today")]);
        assert_eq!(drop_echo(&mut m, &sys), 0);
    }

    #[test]
    fn короткий_обрывок_повтора_убирается_только_целиком_совпавший() {
        let sys = others(&[(120.0, 140.0, "I might ping you, Josh, about a couple of the items.")]);
        let mut m = mic(&[(125.0, 126.0, "of the"), (130.0, 131.0, "Окей.")]);
        assert_eq!(drop_echo(&mut m, &sys), 1);
        assert_eq!(texts(&m), ["Окей."]);
    }

    #[test]
    fn остальные_реплики_микрофона_остаются() {
        let sys = others(&[(0.0, 10.0, "JP, you'll be up next. Nothing too key for this board.")]);
        let mut m = mic(&[
            (0.0, 10.0, "JP you'll be up next nothing too key for this board"),
            (40.0, 50.0, "Hi everyone, yesterday I finished the regional prescriptions."),
        ]);
        assert_eq!(drop_echo(&mut m, &sys), 1);
        assert_eq!(texts(&m), ["Hi everyone, yesterday I finished the regional prescriptions."]);
        assert!(!m.text.is_empty());
    }

    #[test]
    fn без_end_конец_это_начало_следующей_реплики() {
        let mut s = others(&[(0.0, 0.0, "a b c"), (30.0, 0.0, "later words here")]);
        s.segments.iter_mut().for_each(|x| x.end = None);
        assert_eq!(ends(&s.segments), [30.0, 30.0 + LAST_SEGMENT_SEC]);
    }

    #[test]
    fn дорожка_без_сегментов_не_трогается() {
        let sys = TrackResult { segments: vec![], text: "valid concern pretty much".to_string() };
        let mut m = mic(&[(0.0, 5.0, "valid concern pretty much")]);
        assert_eq!(drop_echo(&mut m, &sys), 0);
        assert_eq!(m.segments.len(), 1);
    }

    /// Настоящая встреча: ответы шлюза по двум дорожкам, сохранённые в файлы.
    /// `MEETREC_ECHO_MIC=… MEETREC_ECHO_SYS=… cargo test -- --ignored настоящая`
    #[test]
    #[ignore]
    fn настоящая_встреча() {
        let read = |var: &str, label| {
            let body = std::fs::read_to_string(std::env::var(var).unwrap()).unwrap();
            match crate::transcribe::parse_job_response(&body, label).unwrap() {
                crate::transcribe::JobOutcome::Succeeded(t) => t,
                _ => panic!("задача не succeeded"),
            }
        };
        let mut m = read("MEETREC_ECHO_MIC", Label::Owner);
        let sys = read("MEETREC_ECHO_SYS", Label::Others);
        let было = m.segments.len();
        let убрано = drop_echo(&mut m, &sys);
        println!("убрано {убрано} из {было}");
        for s in &m.segments {
            println!("осталось {:.1}: {}", s.start, s.text);
        }
    }

    #[test]
    fn регистр_знаки_и_ё_не_мешают_совпадению() {
        assert_eq!(words("Ещё, ТЕГ-дизайн!"), ["еще", "тег", "дизайн"]);
    }
}
