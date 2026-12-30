//! Музыка на Станции и на Bluetooth-колонке сразу: подменяем `aplay` и `bluealsactl` скриптами.

use spotify_core::pair::{Pair, Sides, set_volume};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn script(path: &Path, body: String) -> Vec<String> {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    vec![path.display().to_string()]
}

fn dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pair-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn aplay(dir: &Path, bluetooth: &str) -> Vec<String> {
    script(&dir.join("aplay.sh"), format!("case \"$*\" in *bluealsa*) {bluetooth} ;; *) cat > '{0}/station' ;; esac", dir.display()))
}

/// Первая порция, которую взяли обе колонки.
async fn start(pair: &mut Pair, aplay: &[String], pcm: &[u8]) -> bool {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(4) {
        if pair.play(aplay, pcm, 0, Sides::Same) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

#[tokio::test(flavor = "current_thread")]
async fn both_get_the_same_sound_and_the_station_waits() {
    let dir = dir("both");
    let ctl = script(&dir.join("ctl.sh"), "case $1 in list-pcms) echo /org/bluealsa/hci0/dev_00_11_22_33_44_55/a2dpsrc/sink ;; info) printf 'Running: true\\nDelay: 141.7 ms\\n' ;; esac".into());
    let aplay = aplay(&dir, &format!("cat > '{}/bluetooth'", dir.display()));
    let mut pair = Pair::new(ctl);
    let sound = vec![9u8; 7680];
    assert!(start(&mut pair, &aplay, &sound).await);
    assert!(pair.play(&aplay, &sound, 0, Sides::Same));
    pair.finish();
    let read = |name: &str| std::fs::read(dir.join(name)).unwrap_or_default();
    let t = Instant::now();
    let ready = |b: &[u8]| b.iter().filter(|v| **v == 9).count() == 2 * 7680;
    while !(ready(&read("station")) && ready(&read("bluetooth"))) && t.elapsed().as_secs() < 5 {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let (station, bluetooth) = (read("station"), read("bluetooth"));
    assert!(ready(&station) && ready(&bluetooth), "{} {}", station.len(), bluetooth.len());
    let silence = |b: &[u8]| b.iter().take_while(|v| **v == 0).count();
    // Разница тишины в начале и есть задержка Bluetooth: 142 мс по 192 байта.
    assert_eq!(silence(&station) - silence(&bluetooth), 142 * 192);
}

#[tokio::test(flavor = "current_thread")]
async fn without_a_speaker_plays_as_usual() {
    let dir = dir("none");
    let ctl = script(&dir.join("ctl.sh"), "exit 0".into());
    let aplay = aplay(&dir, "cat >/dev/null");
    let mut pair = Pair::new(ctl);
    for _ in 0..10 {
        assert!(!pair.play(&aplay, &[9; 7680], 0, Sides::Same));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!dir.join("station").exists());
}

#[tokio::test(flavor = "current_thread")]
async fn station_plays_on_while_the_speaker_is_busy_and_then_it_joins() {
    let dir = dir("busy");
    let ctl = script(&dir.join("ctl.sh"), "[ $1 = list-pcms ] && echo /org/bluealsa/hci0/dev_00_11_22_33_44_55/a2dpsrc/sink".into());
    // Станция пишет в свой файл при каждом запуске: их число видно.
    let aplay = script(&dir.join("aplay.sh"), format!("case \"$*\" in *bluealsa*) [ -e '{0}/free' ] || exit 1; cat > '{0}/bluetooth' ;; *) echo >> '{0}/starts'; cat > '{0}/station' ;; esac", dir.display()));
    let mut pair = Pair::new(ctl);
    // Левый канал выше нуля, правый ниже: плавные стыки знак не меняют.
    let sound: Vec<u8> = [1000i16, -1000].iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<_>>().repeat(1920);
    let t = Instant::now();
    while !pair.ready() && t.elapsed().as_secs() < 4 {
        pair.look();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(6) {
        assert!(pair.play(&aplay, &sound, 0, Sides::BluetoothLeft), "звук ушёл ядру");
        if t.elapsed() > Duration::from_secs(1) {
            std::fs::write(dir.join("free"), "").unwrap();
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    pair.finish();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let read = |name: &str| std::fs::read(dir.join(name)).unwrap_or_default();
    assert_eq!(read("starts").len(), 1, "Станция не должна прерываться");
    let samples = |b: Vec<u8>| b.chunks_exact(2).map(|s| i16::from_le_bytes([s[0], s[1]])).collect::<Vec<_>>();
    let (station, bluetooth) = (samples(read("station")), samples(read("bluetooth")));
    assert!(bluetooth.iter().any(|s| *s > 0) && bluetooth.iter().all(|s| *s >= 0), "слева — левый канал");
    assert!(station.iter().any(|s| *s > 0), "пока колонка занята, Станция играет оба канала");
    let tail = &station[station.len() - 3840..];
    assert!(tail.iter().any(|s| *s < 0) && tail.iter().all(|s| *s <= 0), "потом — только правый");
}

#[tokio::test(flavor = "current_thread")]
async fn volume_goes_to_the_speaker_itself() {
    let dir = dir("volume");
    let log = dir.join("log");
    let ctl = script(&dir.join("ctl.sh"), format!("case $1 in list-pcms) echo /org/bluealsa/hci0/dev_00_11_22_33_44_55/a2dpsrc/sink ;; volume) echo \"$*\" > '{}' ;; esac", log.display()));
    assert!(set_volume(&ctl, 50).await);
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "volume /org/bluealsa/hci0/dev_00_11_22_33_44_55/a2dpsrc/sink 64 64\n");
    let none = script(&dir.join("none.sh"), "exit 0".into());
    assert!(!set_volume(&none, 50).await);
}

const SPEAKER: &str = "/org/bluealsa/hci0/dev_00_11_22_33_44_55/a2dpsrc/sink";

/// Ждёт, пока найдётся колонка.
async fn found(pair: &mut Pair) {
    let t = Instant::now();
    while !pair.ready() {
        assert!(t.elapsed().as_secs() < 4, "колонка не нашлась");
        pair.look();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn hung_station_player_is_replaced() {
    let dir = dir("hung");
    let ctl = script(&dir.join("ctl.sh"), format!("[ $1 = list-pcms ] && echo {SPEAKER}"));
    // Первый `aplay` динамика ничего не читает и не слушает SIGINT.
    let aplay = script(&dir.join("aplay.sh"), format!("case \"$*\" in *bluealsa*) cat >/dev/null ;; *) echo >> '{0}/starts'; [ -e '{0}/second' ] && exec cat > '{0}/station'; touch '{0}/second'; trap '' INT; sleep 20 ;; esac", dir.display()));
    let mut pair = Pair::new(ctl);
    found(&mut pair).await;
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(7) {
        assert!(pair.play(&aplay, &[9; 7680], 0, Sides::Same));
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert_eq!(std::fs::read(dir.join("starts")).unwrap().len(), 2);
    assert!(std::fs::read(dir.join("station")).unwrap().contains(&9), "после замены звук идёт");
}

#[tokio::test(flavor = "current_thread")]
async fn failing_station_player_is_not_restarted_on_every_chunk() {
    let dir = dir("failing");
    let ctl = script(&dir.join("ctl.sh"), format!("[ $1 = list-pcms ] && echo {SPEAKER}"));
    let aplay = script(&dir.join("aplay.sh"), format!("case \"$*\" in *bluealsa*) cat >/dev/null ;; *) echo >> '{}/starts'; exit 1 ;; esac", dir.display()));
    let mut pair = Pair::new(ctl);
    found(&mut pair).await;
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(3) {
        assert!(pair.play(&aplay, &[9; 7680], 0, Sides::Same));
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert_eq!(std::fs::read(dir.join("starts")).unwrap().len(), 2, "раз в две секунды");
    assert!(!pair.on_mixer());
}

#[tokio::test(flavor = "current_thread")]
async fn failed_answer_does_not_lose_the_speaker() {
    let dir = dir("answer");
    // Первый ответ верный, дальше ошибки, а потом честный пустой список.
    let ctl = script(&dir.join("ctl.sh"), format!("[ $1 = list-pcms ] || exit 0; [ -e '{0}/gone' ] && exit 0; [ -e '{0}/asked' ] && exit 1; touch '{0}/asked'; echo {SPEAKER}", dir.display()));
    let aplay = aplay(&dir, "cat >/dev/null");
    let mut pair = Pair::new(ctl);
    found(&mut pair).await;
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(4) {
        assert!(pair.play(&aplay, &[9; 7680], 0, Sides::Same), "один сбой — не пропажа");
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    std::fs::write(dir.join("gone"), "").unwrap();
    let t = Instant::now();
    while pair.play(&aplay, &[9; 7680], 0, Sides::Same) {
        assert!(t.elapsed().as_secs() < 5, "пропажу не заметили");
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}
