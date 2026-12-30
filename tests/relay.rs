use base64::{Engine, engine::general_purpose::STANDARD as B64};
use jarvis_plugin_sdk::{Value, json};
use spotify_core::relay::{self, Core, Volume};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn pcm(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

fn script(path: &Path, body: String) -> String {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.display().to_string()
}

/// «arecord» читает FIFO, «aplay» дописывает вход в out.pcm и отмечает каждый свой запуск в starts.
struct Rig {
    fifo: PathBuf,
    out: PathBuf,
    starts: PathBuf,
    capture: Vec<String>,
    aplay: Vec<String>,
}

fn setup(tag: &str) -> Rig {
    let dir = std::env::temp_dir().join(format!("relay-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fifo = dir.join("in.pcm");
    assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
    let out = dir.join("out.pcm");
    let starts = dir.join("starts");
    let capture = script(&dir.join("arecord.sh"), format!("exec cat '{}'", fifo.display()));
    let aplay = script(&dir.join("aplay.sh"), format!("echo \"$*\" >> '{}'\ncat >> '{}'", starts.display(), out.display()));
    Rig { fifo, out, starts, capture: vec![capture], aplay: vec![aplay] }
}

impl Rig {
    /// Ядро без `music.pcm`: плагин играет сам.
    fn spawn(&self, volume: &Volume) -> tokio::task::JoinHandle<()> {
        self.spawn_with(volume, core(|_| Err("Метод «music.pcm» недоступен плагину".into())))
    }
    fn spawn_with(&self, volume: &Volume, core: Core) -> tokio::task::JoinHandle<()> {
        relay::spawn(self.capture.clone(), volume.clone(), self.aplay.clone(), core)
    }
    fn starts(&self) -> usize {
        std::fs::read_to_string(&self.starts).unwrap_or_default().lines().count()
    }
}

fn core(reply: impl Fn(&Value) -> Result<Value, String> + Send + Sync + 'static) -> Core {
    let reply = Arc::new(reply);
    Arc::new(move |method, params| {
        assert_eq!(method, "music.pcm");
        let reply = reply.clone();
        Box::pin(async move { reply(&params) })
    })
}

/// Пишет как Soloist в loopback: открыть, записать, закрыть.
async fn soloist_writes(fifo: &Path, data: Vec<u8>) {
    let fifo = fifo.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut f = std::fs::OpenOptions::new().write(true).open(&fifo).unwrap();
        f.write_all(&data).unwrap();
    })
    .await
    .unwrap();
}

async fn wait_len(out: &Path, n: usize) -> Vec<u8> {
    let t = Instant::now();
    loop {
        let got = std::fs::read(out).unwrap_or_default();
        if got.len() >= n || t.elapsed() > Duration::from_secs(5) {
            return got;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[test]
fn not_available_without_soloist_config() {
    let dir = std::env::temp_dir().join(format!("relay-conf-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    assert!(!relay::available(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}

/// После перезагрузки плагин стартует раньше Soloist, а петлю ALSA загружает его start.sh.
/// Ретранслятор включается по конфигу Soloist, а arecord ждёт появления петли сам.
#[test]
fn available_by_soloist_config_before_loopback_is_loaded() {
    let dir = std::env::temp_dir().join(format!("relay-conf-ok-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(relay::SOLOIST_CONF), "pcm.jarvis_spotify { slave { pcm \"hw:Loopback,0,0\" } }").unwrap();
    assert!(relay::available(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn relays_with_volume_and_survives_capture_restart() {
    let rig = setup("main");
    let volume = Volume::default();
    volume.set(0.5);
    let h = rig.spawn(&volume);
    // Тише — сразу: весь звук на половине.
    soloist_writes(&rig.fifo, pcm(&[1000, -2000, 3000, -4000])).await;
    assert_eq!(wait_len(&rig.out, 8).await, pcm(&[500, -1000, 1500, -2000]));
    // arecord завершился (здесь — конец FIFO): ретранслятор поднимает его заново.
    volume.set(0.2);
    soloist_writes(&rig.fifo, pcm(&[1000, 1000])).await;
    let got = wait_len(&rig.out, 12).await;
    assert_eq!(&got[8..], &pcm(&[200, 200])[..]);
    h.abort();
}

#[tokio::test(flavor = "current_thread")]
async fn odd_byte_is_carried_to_the_next_read() {
    let rig = setup("odd");
    let volume = Volume::default();
    volume.set(1.0);
    let h = rig.spawn(&volume);
    let fifo = rig.fifo.clone();
    tokio::task::spawn_blocking(move || {
        let mut f = std::fs::OpenOptions::new().write(true).open(&fifo).unwrap();
        let data = pcm(&[1234, -1234]);
        f.write_all(&data[..3]).unwrap();
        f.flush().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        f.write_all(&data[3..]).unwrap();
    })
    .await
    .unwrap();
    assert_eq!(wait_len(&rig.out, 4).await, pcm(&[1234, -1234]));
    h.abort();
}

/// Loopback без Soloist отдаёт нули: aplay не открывается.
#[tokio::test(flavor = "current_thread")]
async fn silence_opens_no_aplay() {
    let rig = setup("silent");
    let h = rig.spawn(&Volume::default());
    soloist_writes(&rig.fifo, vec![0; 7680 * 3]).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(rig.starts(), 0);
    h.abort();
}

/// Тишина дольше `IDLE` посреди потока: aplay отпущен, следующая музыка открывает новый.
#[tokio::test(flavor = "current_thread")]
async fn long_silence_releases_aplay_and_music_comes_back() {
    let rig = setup("idle");
    let volume = Volume::default();
    volume.set(1.0);
    let h = rig.spawn(&volume);
    let fifo = rig.fifo.clone();
    // Soloist пишет непрерывно, как в loopback: звук, затем нули в реальном темпе, затем звук.
    let writer = std::thread::spawn(move || {
        let mut f = std::fs::OpenOptions::new().write(true).open(&fifo).unwrap();
        f.write_all(&pcm(&[1, 2])).unwrap();
        let until = Instant::now() + relay::IDLE + Duration::from_millis(600);
        while Instant::now() < until {
            f.write_all(&[0; 3840]).unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(300));
        f.write_all(&pcm(&[3, 4])).unwrap();
        std::thread::sleep(Duration::from_millis(500));
    });
    tokio::task::spawn_blocking(move || writer.join().unwrap()).await.unwrap();
    let t = Instant::now();
    while !std::fs::read(&rig.out).unwrap_or_default().ends_with(&pcm(&[3, 4])) && t.elapsed().as_secs() < 5 {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let got = std::fs::read(&rig.out).unwrap();
    assert!(got.starts_with(&pcm(&[1, 2])), "{:?}", &got[..8]);
    assert!(got.ends_with(&pcm(&[3, 4])));
    assert_eq!(rig.starts(), 2);
    h.abort();
}

/// Колонку Bluetooth ведёт ядро: весь звук уходит ему с громкостью, своего `aplay` нет.
#[tokio::test(flavor = "current_thread")]
async fn core_plays_the_sound_when_it_owns_the_output() {
    let rig = setup("core");
    let volume = Volume::default();
    volume.set(0.5);
    let calls: Arc<Mutex<Vec<(bool, Vec<u8>)>>> = Arc::default();
    let log = calls.clone();
    let h = rig.spawn_with(&volume, core(move |p| {
        let pcm = B64.decode(p["pcm"].as_str().unwrap()).unwrap();
        let active = !pcm.is_empty();
        log.lock().unwrap().push((p["first"] == true, pcm));
        Ok(json!({"active": active, "paced": true, "pcm": ""}))
    }));
    soloist_writes(&rig.fifo, pcm(&[1000, -2000, 3000, -4000])).await;
    let t = Instant::now();
    while calls.lock().unwrap().len() < 2 && t.elapsed().as_secs() < 5 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Пустая порция в конце: ядро доигрывает и закрывает поток.
    assert_eq!(*calls.lock().unwrap(), [(true, pcm(&[500, -1000, 1500, -2000])), (false, vec![])]);
    assert_eq!(rig.starts(), 0);
    assert!(volume.live());
    h.abort();
}

/// Эквалайзер на Станции: ядро вернуло обработанный звук, играем его, а не исходный.
#[tokio::test(flavor = "current_thread")]
async fn sound_processed_by_the_core_is_played_here_on_the_named_device() {
    let rig = setup("eq");
    let volume = Volume::default();
    volume.set(1.0);
    let h = rig.spawn_with(&volume, core(|p| {
        let n = B64.decode(p["pcm"].as_str().unwrap()).unwrap().len() / 2;
        Ok(json!({"active": n > 0, "paced": false, "pcm": B64.encode(pcm(&vec![7; n])), "device": "speaker"}))
    }));
    soloist_writes(&rig.fifo, pcm(&[1000, 1000, 1000, 1000])).await;
    assert_eq!(wait_len(&rig.out, 8).await, pcm(&[7; 4]));
    assert!(std::fs::read_to_string(&rig.starts).unwrap().contains("-D speaker"));
    h.abort();
}

/// Разовый сбой ядра звук не прерывает: порция играет здесь.
#[tokio::test(flavor = "current_thread")]
async fn failed_call_falls_back_to_the_station_speaker() {
    let rig = setup("fail");
    let volume = Volume::default();
    volume.set(1.0);
    let h = rig.spawn_with(&volume, core(|_| Err("Плагин занят".into())));
    soloist_writes(&rig.fifo, pcm(&[5, 6])).await;
    assert_eq!(wait_len(&rig.out, 4).await, pcm(&[5, 6]));
    assert!(std::fs::read_to_string(&rig.starts).unwrap().contains("-D default"));
    h.abort();
}

/// После загрузки музыка бывает раньше, чем плагин найдёт колонку: ядро уже заняло её. Просим отпустить и больше звук
/// ядру не даём, иначе обе колонки заикаются.
#[tokio::test(flavor = "current_thread")]
async fn core_is_asked_to_release_the_bluetooth_speaker() {
    let rig = setup("release");
    let ctl = script(&rig.out.with_file_name("ctl.sh"), "[ $1 = list-pcms ] && sleep 0.3 && echo /org/bluealsa/hci0/dev_00_11_22_33_44_55/a2dpsrc/sink".into());
    // SAFETY: другие тесты этого файла `bluealsactl` не зовут.
    unsafe { std::env::set_var("JARVIS_SPOTIFY_BLUEALSA", &ctl) };
    let calls: Arc<Mutex<Vec<(bool, bool)>>> = Arc::default();
    let seen = calls.clone();
    let volume = Volume::default();
    volume.set_pair(Some((0, spotify_core::pair::Sides::Same)));
    let task = rig.spawn_with(&volume, core(move |p| {
        seen.lock().unwrap().push((p["first"] == true, p["pcm"] == ""));
        Ok(json!({"active": p["pcm"] != "", "paced": true, "pcm": ""}))
    }));
    let fifo = rig.fifo.clone();
    let writer = tokio::task::spawn_blocking(move || {
        let mut f = std::fs::OpenOptions::new().write(true).open(&fifo).unwrap();
        for _ in 0..75 {
            f.write_all(&pcm(&[1000; 3840])).unwrap();
            std::thread::sleep(Duration::from_millis(40));
        }
    });
    tokio::time::sleep(Duration::from_millis(2000)).await;
    let before = calls.lock().unwrap().clone();
    assert!(volume.on_mixer(), "играет наш aplay");
    // Режим выключили посреди песни, дальше играет ядро.
    volume.set_pair(None);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(calls.lock().unwrap().len() > before.len(), "звук снова у ядра");
    assert!(!volume.on_mixer(), "к микшеру подключено уже не наше");
    writer.await.unwrap();
    let calls = before;
    let released = calls.iter().position(|c| *c == (true, true)).expect("ядро не просили отпустить колонку");
    assert!(released > 0, "сначала звук шёл ядру");
    assert_eq!(calls.len(), released + 1, "после этого ядру звука не даём: {calls:?}");
    let starts = std::fs::read_to_string(&rig.starts).unwrap();
    assert_eq!((starts.matches("-D default").count(), starts.matches("-D bluealsa").count()), (1, 1), "{starts}");
    task.abort();
}
