//! Музыка сразу на Станции и на Bluetooth-колонке.
//!
//! Bluetooth-колонка слышна позже динамика Станции, поэтому Станция ждёт. Одной паузы в начале мало: `aplay`
//! открывает выходы за разное время, и запас каждый раз получается другим. Поэтому буферы обоих `aplay` всегда
//! полны, всё лишнее стоит в нашей очереди, а её длину видно точно. Отклонилась от нужной — поправляем.
//! Часы у обоих выходов одни, самой Станции, так что в пути очереди не расходятся.

use crate::relay::{Player, WRITE_TIMEOUT};
use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

const FRAME: usize = 4;
/// Байт S16_LE 48 кГц стерео в миллисекунде.
const MS: usize = 192;
/// Запас в нашей очереди: звук приходит порциями по 40 мс.
const BASE: i32 = 60;
/// Буферы `aplay`. Динамик Станции — микшер на 160 мс, больше он не даёт.
const STATION_BUFFER: i32 = 160;
const BLUETOOTH_BUFFER: i32 = 240;
/// Меньше страницы канал не бывает.
const PIPE: usize = 4096;
/// Задержка BlueALSA, пока она не измерена: столько бывает у SBC.
const USUAL_DELAY: i32 = 140;
/// Столько порций усредняем, прежде чем поправлять очередь.
const WINDOW: usize = 15;
/// Такую разницу на слух не заметить, а поправка слышна.
const TOLERANCE: usize = 6 * MS;
/// Плавный стык на месте поправки.
const FADE: usize = 4 * MS;
const POLL: Duration = Duration::from_secs(3);
/// Колонка занята или пропала: снова пробуем через столько.
const RETRY: Duration = Duration::from_secs(2);
/// Пока музыки нет, ищем колонку реже.
const POLL_IDLE: Duration = Duration::from_secs(10);
/// Столько ядро закрывает колонку, когда его попросили.
const RELEASE: Duration = Duration::from_millis(300);
/// Проработал столько — колонка наша: занятую `aplay` бросает сразу.
const PROVEN: Duration = Duration::from_secs(1);
/// Bluetooth-колонка начинает не сразу: BlueZ сам ждёт её ответа 6 секунд.
const BLUETOOTH_TIMEOUT: Duration = Duration::from_secs(10);

/// Что играет каждая колонка.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Sides {
    /// Обе — одно и то же.
    #[default]
    Same,
    BluetoothLeft,
    BluetoothRight,
}

impl Sides {
    /// По варианту из настроек. Незнакомый — одинаково на обеих.
    pub fn parse(option: &str) -> Self {
        match option {
            "Стерео: Bluetooth слева" => Self::BluetoothLeft,
            "Стерео: Bluetooth справа" => Self::BluetoothRight,
            _ => Self::Same,
        }
    }

    /// Звук для Станции и для Bluetooth-колонки.
    fn split(self, pcm: &[u8]) -> (Vec<u8>, Vec<u8>) {
        match self {
            Self::Same => (pcm.to_vec(), pcm.to_vec()),
            Self::BluetoothLeft => (channel(pcm, 1), channel(pcm, 0)),
            Self::BluetoothRight => (channel(pcm, 0), channel(pcm, 1)),
        }
    }
}

/// Один канал стерео, повторённый в обоих: у колонки может быть и один динамик, и два.
fn channel(pcm: &[u8], n: usize) -> Vec<u8> {
    pcm.chunks_exact(FRAME).flat_map(|f| [f[n * 2], f[n * 2 + 1], f[n * 2], f[n * 2 + 1]]).collect()
}

/// На сколько миллисекунд звук должен задержаться в очереди Станции и в очереди Bluetooth.
/// `trim` — поправка хозяина: больше нуля — Станция отстаёт, меньше — опережает.
pub fn targets(bluetooth_delay: i32, trim: i32) -> (i32, i32) {
    let wait = BLUETOOTH_BUFFER + bluetooth_delay - STATION_BUFFER + trim;
    (BASE + wait.max(0), BASE + (-wait).max(0))
}

/// Имя выхода ALSA по пути BlueALSA: `/org/bluealsa/hci0/dev_2C_81_…/a2dpsrc/sink`.
pub fn device(path: &str) -> Option<String> {
    let path = path.trim().strip_suffix("/a2dpsrc/sink")?;
    let mac = path.rsplit('/').next()?.strip_prefix("dev_")?;
    (mac.len() == 17 && mac.bytes().all(|b| b.is_ascii_hexdigit() || b == b'_'))
        .then(|| format!("bluealsa:DEV={},PROFILE=a2dp", mac.replace('_', ":")))
}

/// Задержка из `bluealsactl info`. Пока звук не идёт, число там не настоящее.
pub fn delay(info: &str) -> Option<i32> {
    let field = |name: &str| info.lines().find_map(|l| l.trim().strip_prefix(name)).map(str::trim);
    if field("Running:") != Some("true") {
        return None;
    }
    let ms: f32 = field("Delay:")?.trim_end_matches("ms").trim().parse().ok()?;
    (0.0..2000.0).contains(&ms).then_some(ms.round() as i32)
}

/// Плавно убирает или возвращает звук у края порции.
fn fade(part: &mut [u8], out: bool) {
    let frames = (part.len() / FRAME).max(1) as i32;
    for (i, s) in part.chunks_exact_mut(2).enumerate() {
        let i = (i / 2) as i32;
        let k = if out { frames - i } else { i };
        let v = i32::from(i16::from_le_bytes([s[0], s[1]])) * k / frames;
        s.copy_from_slice(&(v as i16).to_le_bytes());
    }
}

/// Удлиняет или укорачивает очередь: `have` — её средняя длина, `want` — нужная.
fn adjust(queue: &mut VecDeque<u8>, have: usize, want: usize) {
    if have.abs_diff(want) <= TOLERANCE {
        return;
    }
    let q = queue.make_contiguous();
    if have < want {
        let edge = q.len().min(FADE) / FRAME * FRAME;
        fade(&mut q[..edge], false);
        let pad = (want - have) / FRAME * FRAME;
        for _ in 0..pad {
            queue.push_front(0);
        }
    } else {
        let cut = ((have - want).min(q.len())) / FRAME * FRAME;
        let edge = (q.len() - cut).min(FADE) / FRAME * FRAME;
        fade(&mut q[cut..cut + edge], false);
        queue.drain(..cut);
    }
}

/// Один выход: свой `aplay` и своя очередь.
struct Line {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    /// Нужная длина очереди в байтах.
    want: Arc<AtomicUsize>,
}

impl Line {
    fn open(aplay: &[String], device: &str, buffer: i32, want_ms: i32) -> std::io::Result<Self> {
        let mut child = Player::start(
            tokio::process::Command::new(&aplay[0])
                .args(&aplay[1..])
                .args(["-D", device, "-B", &(buffer * 1000).to_string(), "-F", "20000"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null()),
        )?;
        let input = child.0.stdin.take().ok_or_else(|| std::io::Error::other("нет входа aplay"))?;
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: обычный системный вызов, дескриптор открыт. Не вышло — канал длиннее, очередь это учтёт.
            unsafe { libc::fcntl(input.as_raw_fd(), libc::F_SETPIPE_SZ, PIPE as libc::c_int) };
        }
        let want = Arc::new(AtomicUsize::new(want_ms as usize * MS));
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(feed(device.to_string(), child, input, rx, want.clone(), buffer as usize * MS + PIPE));
        Ok(Self { tx, want })
    }

    /// `false` — `aplay` вышел.
    fn play(&self, pcm: Vec<u8>, want_ms: i32) -> bool {
        self.want.store(want_ms as usize * MS, Ordering::Relaxed);
        self.tx.send(pcm).is_ok()
    }
}

/// `buffered` — сколько звука держат канал и `aplay`: в начале наполняем их тишиной.
async fn feed(name: String, mut child: Player, mut input: tokio::process::ChildStdin, mut rx: mpsc::UnboundedReceiver<Vec<u8>>, want: Arc<AtomicUsize>, buffered: usize) {
    let mut queue: VecDeque<u8> = vec![0; buffered + want.load(Ordering::Relaxed)].into();
    let patience = if name == "default" { WRITE_TIMEOUT } else { BLUETOOTH_TIMEOUT };
    // Когда `aplay` в последний раз взял звук или очередь была пуста.
    let mut moved = Instant::now();
    let (mut sum, mut count, mut used) = (0, 0, want.load(Ordering::Relaxed));
    loop {
        let next = queue.as_slices().0;
        tokio::select! {
            biased;
            pcm = rx.recv() => {
                let Some(pcm) = pcm else { break };
                if queue.is_empty() {
                    moved = Instant::now();
                }
                queue.extend(pcm);
                let now = want.load(Ordering::Relaxed);
                if now != used {
                    // Хозяин сдвинул поправку: меряем заново.
                    (sum, count, used) = (0, 0, now);
                }
                sum += queue.len();
                count += 1;
                if count == WINDOW {
                    let have = sum / count;
                    // Очередь пуста — `aplay` захлебнулся, и его буфер тоже пуст.
                    let fill = if have < want.load(Ordering::Relaxed) / 4 { buffered } else { 0 };
                    adjust(&mut queue, have, now + fill);
                    (sum, count) = (0, 0);
                }
            }
            written = input.write(next), if !next.is_empty() => match written {
                Ok(n) if n > 0 => {
                    queue.drain(..n);
                    moved = Instant::now();
                }
                _ => return,
            },
            _ = tokio::time::sleep_until((moved + patience).into()), if !next.is_empty() => {
                eprintln!("spotify-плагин: {name}: ALSA не принимает звук, открываю заново");
                drop(rx);
                child.stop().await;
                return;
            }
        }
    }
    // Конец звука: доигрываем очередь и ждём, пока `aplay` выйдет сам.
    let _ = tokio::time::timeout(Duration::from_secs(3), input.write_all(queue.make_contiguous())).await;
    drop(input);
    if tokio::time::timeout(Duration::from_secs(1), child.0.wait()).await.is_err() {
        child.stop().await;
    }
}

/// Полная громкость A2DP.
const LOUDEST: i32 = 127;

/// Проценты в шаг громкости A2DP.
fn steps(percent: i32) -> i32 {
    (percent.clamp(0, 100) * LOUDEST + 50) / 100
}

/// Ответ `bluealsactl`. None — ошибка или нет ответа.
async fn ask(ctl: &[String], args: &[&str]) -> Option<String> {
    let mut cmd = tokio::process::Command::new(&ctl[0]);
    cmd.args(&ctl[1..]).args(args).stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(2), cmd.output()).await.ok()?.ok()?;
    out.status.success().then(|| String::from_utf8(out.stdout).ok())?
}

/// Громкость Bluetooth-колонки. `false` — колонки нет или она не приняла.
pub async fn set_volume(ctl: &[String], percent: i32) -> bool {
    let list = ask(ctl, &["list-pcms"]).await.unwrap_or_default();
    let Some(path) = list.lines().map(str::trim).find(|l| device(l).is_some()) else { return false };
    let v = steps(percent).to_string();
    ask(ctl, &["volume", path, &v, &v]).await.is_some()
}

#[derive(Default)]
struct Found {
    device: Option<String>,
    delay: Option<i32>,
}

/// Обе колонки. Живёт, пока жив ретранслятор: в тишине выходы закрыты.
///
/// Bluetooth-колонку пускают к одному `aplay`. Занята — Станция играет дальше одна, а колонка присоединяется, когда
/// освободится: отдай мы звук ядру, оно само заняло бы её и уже не отпустило.
pub struct Pair {
    /// Команда `bluealsactl`.
    ctl: Vec<String>,
    found: Arc<Mutex<Found>>,
    polled: Option<Instant>,
    station: Option<Line>,
    bluetooth: Option<(String, Line, Instant)>,
    /// Раньше этого колонку не открываем.
    retry: Option<Instant>,
    /// То же для динамика Станции.
    station_retry: Option<Instant>,
    /// Прошлая попытка сорвалась: пока новая не проверена, Станция играет оба канала.
    doubt: bool,
}

impl Pair {
    pub fn new(ctl: Vec<String>) -> Self {
        Self { ctl, found: Arc::default(), polled: None, station: None, bluetooth: None, retry: None, station_retry: None, doubt: false }
    }

    /// Ищет колонку, пока музыки нет: к первому звуку она уже известна.
    pub fn look(&mut self) {
        self.poll(POLL_IDLE);
    }

    /// Колонка подключена.
    pub fn ready(&self) -> bool {
        self.found.lock().unwrap().device.is_some()
    }

    /// Колонку только что попросили освободить: дадим ей на это время.
    pub fn wait(&mut self) {
        self.retry = Some(Instant::now() + RELEASE);
    }

    /// Ищет колонку и её задержку, не задерживая звук.
    fn poll(&mut self, every: Duration) {
        if self.polled.is_some_and(|at| at.elapsed() < every) {
            return;
        }
        self.polled = Some(Instant::now());
        let (ctl, found) = (self.ctl.clone(), self.found.clone());
        tokio::spawn(async move {
            // Не ответил — это ещё не пропажа колонки: верим прошлому ответу.
            let Some(list) = ask(&ctl, &["list-pcms"]).await else { return };
            let path = list.lines().find(|l| device(l).is_some());
            let measured = match path {
                Some(path) => ask(&ctl, &["info", path.trim()]).await.as_deref().and_then(delay),
                None => None,
            };
            let mut found = found.lock().unwrap();
            let device = path.and_then(device);
            if found.device != device {
                *found = Found { device, delay: None };
            }
            // Мелкие колебания не догоняем: каждая поправка слышна.
            if let Some(new) = measured
                && found.delay.is_none_or(|old| (old - new).abs() > 8)
            {
                eprintln!("spotify-плагин: обе колонки, задержка Bluetooth {new} мс");
                found.delay = Some(new);
            }
        });
    }

    /// Играет порцию на обеих. `false` — Bluetooth-колонки нет: играйте как обычно.
    pub fn play(&mut self, aplay: &[String], pcm: &[u8], trim: i32, sides: Sides) -> bool {
        self.poll(POLL);
        let (device, delay) = {
            let found = self.found.lock().unwrap();
            (found.device.clone(), found.delay.unwrap_or(USUAL_DELAY))
        };
        let Some(device) = device else {
            self.finish();
            return false;
        };
        let (here, there) = targets(delay, trim);
        if self.bluetooth.as_ref().is_some_and(|(name, ..)| *name != device) {
            self.bluetooth = None;
        }
        if self.bluetooth.is_none() && self.retry.is_none_or(|at| at <= Instant::now()) {
            self.bluetooth = Line::open(aplay, &device, BLUETOOTH_BUFFER, there).ok().map(|line| (device, line, Instant::now()));
        }
        if self.doubt && self.bluetooth.as_ref().is_some_and(|(.., at)| at.elapsed() >= PROVEN) {
            self.doubt = false;
        }
        let (ours, theirs) = sides.split(pcm);
        let joined = self.bluetooth.as_ref().is_some_and(|(_, line, _)| line.play(theirs, there));
        if !joined && (self.bluetooth.take().is_some() || self.retry.is_none_or(|at| at <= Instant::now())) {
            if !self.doubt {
                eprintln!("spotify-плагин: Bluetooth-колонка занята, пока играет одна Станция");
            }
            (self.retry, self.doubt) = (Some(Instant::now() + RETRY), true);
        }
        // Колонка молчит — её канал не должен пропасть.
        let ours = if joined && !self.doubt { ours } else { pcm.to_vec() };
        if self.station.is_none() && self.station_retry.is_none_or(|at| at <= Instant::now()) {
            self.station = Line::open(aplay, "default", STATION_BUFFER, here).ok();
            self.station_retry = Some(Instant::now() + RETRY);
        }
        if self.station.as_ref().is_some_and(|line| !line.play(ours, here)) {
            eprintln!("spotify-плагин: динамик Станции не принял звук, скоро попробую снова");
            (self.station, self.station_retry) = (None, Some(Instant::now() + RETRY));
        }
        true
    }

    /// Наш `aplay` подключён к микшеру Станции.
    pub fn on_mixer(&self) -> bool {
        self.station.is_some()
    }

    /// Музыка смолкла: выходы доиграют и закроются сами.
    pub fn finish(&mut self) {
        (self.station, self.bluetooth, self.station_retry) = (None, None, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn station_waits_for_bluetooth_and_trim_shifts_either_side() {
        assert_eq!(targets(140, 0), (BASE + 220, BASE));
        assert_eq!(targets(140, 300), (BASE + 520, BASE));
        // Поправка больше самой задержки: ждёт уже Bluetooth.
        assert_eq!(targets(140, -300), (BASE, BASE + 80));
    }

    #[test]
    fn finds_the_speaker_but_not_a_phone() {
        assert_eq!(device("/org/bluealsa/hci0/dev_00_11_22_AA_BB_CC/a2dpsrc/sink\n").as_deref(), Some("bluealsa:DEV=00:11:22:AA:BB:CC,PROFILE=a2dp"));
        assert_eq!(device("/org/bluealsa/hci0/dev_00_11_22_AA_BB_CC/a2dpsnk/source"), None);
        assert_eq!(device("/org/bluealsa/hci0/dev_$(reboot)/a2dpsrc/sink"), None);
    }

    #[test]
    fn each_speaker_gets_its_channel() {
        let pcm = [1, 2, 3, 4, 5, 6, 7, 8];
        let (left, right) = (vec![1, 2, 1, 2, 5, 6, 5, 6], vec![3, 4, 3, 4, 7, 8, 7, 8]);
        assert_eq!(Sides::parse("Одинаково на обеих").split(&pcm), (pcm.to_vec(), pcm.to_vec()));
        assert_eq!(Sides::parse("Стерео: Bluetooth слева").split(&pcm), (right.clone(), left.clone()));
        assert_eq!(Sides::parse("Стерео: Bluetooth справа").split(&pcm), (left, right));
        // Варианты в настройках — те же, что понимает код.
        let m: serde_json::Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let field = m["settings"].as_array().unwrap().iter().find(|s| s["key"] == "both_sides").unwrap();
        let parsed: Vec<_> = field["options"].as_array().unwrap().iter().map(|o| Sides::parse(o.as_str().unwrap())).collect();
        assert_eq!(parsed, [Sides::Same, Sides::BluetoothLeft, Sides::BluetoothRight]);
    }

    #[test]
    fn percent_becomes_a_bluetooth_step() {
        assert_eq!([0, 1, 56, 100, 300].map(steps), [0, 1, 71, 127, 127]);
    }

    #[test]
    fn delay_counts_only_while_playing() {
        assert_eq!(delay("Running: true\nDelay: 141.7 ms\nClientDelay: 0.0 ms\n"), Some(142));
        assert_eq!(delay("Running: false\nDelay: 15.0 ms\n"), None);
        assert_eq!(delay(""), None);
    }

    #[test]
    fn queue_is_padded_trimmed_and_left_alone() {
        let full = |ms: usize| -> VecDeque<u8> { vec![7; ms * MS].into() };
        let mut q = full(100);
        adjust(&mut q, 100 * MS, 104 * MS);
        assert_eq!(q, full(100), "мелочь не трогаем");
        adjust(&mut q, 100 * MS, 150 * MS);
        assert_eq!(q.len(), 150 * MS);
        assert!(q.iter().take(50 * MS).all(|b| *b == 0));
        adjust(&mut q, 150 * MS, 30 * MS);
        assert_eq!(q.len(), 30 * MS);
        // Средняя длина больше нынешней: убираем не больше, чем есть.
        adjust(&mut q, 500 * MS, 10 * MS);
        assert!(q.is_empty());
    }
}
