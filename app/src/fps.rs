//! Images par seconde du jeu et à-coups, mesurés pendant un test : l'addon les envoie par le
//! bandeau (`/chevaliers perf on`, deux fois par seconde) et cette sonde les lit à l'écran.
//! Sert à vérifier qu'un modèle de traduction ne gêne pas le jeu, et à régler la traduction
//! sur ce que le jeu tolère (plus longue image de chaque demi-seconde).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Perf {
    pub fps: f32,
    /// Plus longue image de la demi-seconde, en millisecondes (addon 0.8 et suivants).
    pub worst_ms: Option<f32>,
}

pub struct FpsProbe {
    samples: Arc<Mutex<Vec<(Instant, Perf)>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// Trame de performance : images par seconde × 10 sur 2 octets, puis plus longue image en
/// millisecondes sur 2 octets.
pub fn parse_perf(payload: &[u8]) -> Option<Perf> {
    if payload.len() < 2 {
        return None;
    }
    Some(Perf {
        fps: u16::from_be_bytes([payload[0], payload[1]]) as f32 / 10.0,
        worst_ms: (payload.len() >= 4).then(|| u16::from_be_bytes([payload[2], payload[3]]) as f32),
    })
}

impl FpsProbe {
    #[cfg(windows)]
    pub fn start() -> Result<FpsProbe, String> {
        use crate::decode::decode;
        let samples: Arc<Mutex<Vec<(Instant, Perf)>>> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (s2, stop2) = (samples.clone(), stop.clone());
        // Le capteur est créé dans le fil de mesure (ressources Windows propres à ce fil).
        let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let handle = std::thread::spawn(move || {
            let mut cap = match crate::capture_win::Capturer::new(0, 48) {
                Ok(c) => {
                    let _ = tx.send(Ok(()));
                    c
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            };
            let mut last: Option<u16> = None;
            while !stop2.load(Ordering::Relaxed) {
                if let Ok(img) = cap.grab() {
                    if let Ok(d) = decode(&img) {
                        if d.frame.ftype == crate::proto::FRAME_PERF && last != Some(d.frame.seq) {
                            last = Some(d.frame.seq);
                            if let Some(f) = parse_perf(&d.frame.payload) {
                                s2.lock().unwrap().push((Instant::now(), f));
                            }
                        }
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(4));
            }
        });
        rx.recv().map_err(|e| e.to_string())??;
        Ok(FpsProbe {
            samples,
            stop,
            handle: Some(handle),
        })
    }

    #[cfg(not(windows))]
    pub fn start() -> Result<FpsProbe, String> {
        Err("la mesure des images par seconde lit l'écran de Windows".into())
    }

    /// Mesures datées reçues entre deux instants.
    pub fn timed_between(&self, a: Instant, b: Instant) -> Vec<(Instant, Perf)> {
        self.samples.lock().unwrap().iter().filter(|(t, _)| *t >= a && *t <= b).copied().collect()
    }

}

impl Drop for FpsProbe {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perf_values() {
        assert_eq!(parse_perf(&[0x01, 0xB8]), Some(Perf { fps: 44.0, worst_ms: None }));
        assert_eq!(parse_perf(&[0x01, 0xB8, 0x01, 0x2C]), Some(Perf { fps: 44.0, worst_ms: Some(300.0) }));
        assert_eq!(parse_perf(&[1]), None);
    }
}


/// Cadence d'affichage (0.18.0) : le chat traduit et les bulles sont dessinés au rythme de
/// l'écran où tourne WoW (fréquence de composition de Windows), entre 30 et 240 images par
/// seconde ; 60 si elle est inconnue.
pub fn frame_period(hz: f64) -> Duration {
    let hz = if hz.is_finite() && hz >= 1.0 { hz.clamp(30.0, 240.0) } else { 60.0 };
    Duration::from_secs_f64(1.0 / hz)
}

/// Cadence du dessin (0.18.0) : les images par seconde du jeu (trame de vie de l'addon), sans
/// dépasser la fréquence de l'écran ; la fréquence de l'écran seule si le jeu ne les donne pas.
pub fn draw_period(screen: Duration, game_fps: u8) -> Duration {
    if game_fps == 0 {
        return screen;
    }
    frame_period(game_fps as f64).max(screen)
}

/// Dernière cadence relevée (nanosecondes), lue par le chat miroir pour son effacement progressif.
static PERIOD_NS: AtomicU64 = AtomicU64::new(16_666_667);

pub fn set_display_period(d: Duration) {
    PERIOD_NS.store(d.as_nanos() as u64, Ordering::Relaxed);
}

pub fn display_period() -> Duration {
    Duration::from_nanos(PERIOD_NS.load(Ordering::Relaxed))
}

#[cfg(test)]
mod cadence_tests {
    use super::*;

    #[test]
    fn frame_period_follows_the_screen() {
        assert_eq!(frame_period(60.0), Duration::from_secs_f64(1.0 / 60.0));
        assert_eq!(frame_period(144.0), Duration::from_secs_f64(1.0 / 144.0));
        assert_eq!(frame_period(500.0), Duration::from_secs_f64(1.0 / 240.0));
        assert_eq!(frame_period(24.0), Duration::from_secs_f64(1.0 / 30.0));
        assert_eq!(frame_period(0.0), Duration::from_secs_f64(1.0 / 60.0));
        assert_eq!(frame_period(f64::NAN), Duration::from_secs_f64(1.0 / 60.0));
        // Jeu à 60 images par seconde sur un écran à 144 Hz : 60 ; jeu à 200 : l'écran (144).
        let screen = frame_period(144.0);
        assert_eq!(draw_period(screen, 60), frame_period(60.0));
        assert_eq!(draw_period(screen, 200), screen);
        assert_eq!(draw_period(screen, 0), screen);
        // Jeu à 20 images par seconde : jamais moins de 30 dessins par seconde.
        assert_eq!(draw_period(screen, 20), frame_period(30.0));
    }
}
