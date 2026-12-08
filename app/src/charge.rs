//! Bascule selon la charge (0.18.0) : le modèle suit le lot de messages à traduire, presque en
//! temps réel, sans rien montrer au joueur.
//!
//! Échelle des modèles (du meilleur au plus rapide, ceux installés et qui tiennent) : catégorie
//! high (lent puis rapide), medium (lent puis rapide), low (lent puis rapide). Le haut de l'échelle
//! est le modèle que la mémoire vidéo permet (gouverneur).
//! - Descente, dégressive et immédiate : dès que le lot en attente demanderait plus de
//!   `DOWN_BACKLOG` secondes au modèle actif (ou qu'il arrive plus de messages qu'il n'en traduit),
//!   pendant `DOWN_FOR`, le modèle passe directement au premier barreau plus bas qui viderait ce
//!   lot à temps (le plus rapide s'il n'y en a aucun).
//! - Remontée, un barreau à la fois : lot presque vide pendant `UP_FOR`, et le barreau au-dessus
//!   suit le débit avec de la marge.
//! - Pendant un chargement, le modèle de secours (le rapide de la catégorie low, gardé chargé à
//!   côté) traduit : aucune attente pour le joueur.
//! - Hors combat seulement ; au moins `MIN_STAY` entre deux bascules (`MIN_STAY_UP` avant de
//!   remonter).
//!
//! Débits visés (demande du 08/12/2026) : low de 1 à 4 messages par seconde, medium de 1 à 4
//! toutes les 2 s, high de 1 à 4 toutes les 3 s.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

/// Travail en attente au-delà duquel le modèle descend (secondes).
pub const DOWN_BACKLOG: f64 = 3.0;
/// Durée pendant laquelle le lot doit rester trop gros avant la descente.
pub const DOWN_FOR: Duration = Duration::from_millis(1500);
/// Calme pendant ce temps avant de remonter d'un barreau.
pub const UP_FOR: Duration = Duration::from_secs(12);
/// Temps minimal entre deux bascules, et avant une remontée.
pub const MIN_STAY: Duration = Duration::from_secs(6);
pub const MIN_STAY_UP: Duration = Duration::from_secs(15);
/// Fenêtre du débit des messages reçus.
const WINDOW: Duration = Duration::from_secs(15);
/// Marge de la remontée : le barreau au-dessus doit suivre le débit avec cette marge.
const UP_MARGIN: f64 = 0.6;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Switch {
    Stay,
    /// Descendre à ce barreau, plus rapide.
    Down(usize),
    /// Remonter à ce barreau (un seul à la fois).
    Up(usize),
}

/// Barreau de l'échelle : position dans la chaîne et temps d'un message estimé (secondes).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rung {
    pub pos: usize,
    pub latency: f64,
}

/// État de la bascule selon la charge.
#[derive(Default)]
pub struct Charge {
    /// Haut de l'échelle quand un barreau plus bas le remplace.
    home: Option<usize>,
    arrivals: VecDeque<Instant>,
    loaded_since: Option<Instant>,
    calm_since: Option<Instant>,
    switched: Option<Instant>,
    /// Temps médian d'un message mesuré pour chaque barreau (remplace l'estimation).
    latency: HashMap<usize, f64>,
}

impl Charge {
    pub fn new() -> Charge {
        Charge::default()
    }

    /// Un message reçu à traduire.
    pub fn arrival(&mut self, now: Instant) {
        self.arrivals.push_back(now);
        while self.arrivals.front().is_some_and(|t| now.saturating_duration_since(*t) > WINDOW) {
            self.arrivals.pop_front();
        }
    }

    /// Messages reçus par seconde sur la fenêtre.
    pub fn rate(&self, now: Instant) -> f64 {
        let n = self.arrivals.iter().filter(|t| now.saturating_duration_since(**t) <= WINDOW).count();
        n as f64 / WINDOW.as_secs_f64()
    }

    /// Temps médian d'un message mesuré pour un barreau.
    pub fn measured(&mut self, pos: usize, median: f64) {
        if median > 0.0 {
            self.latency.insert(pos, median);
        }
    }

    /// Temps d'un message d'un barreau : mesuré, sinon estimé.
    pub fn latency_of(&self, r: Rung) -> f64 {
        self.latency.get(&r.pos).copied().unwrap_or(r.latency)
    }

    /// Le modèle a changé pour une autre raison (mémoire vidéo, échec, langue) : la bascule
    /// repart de lui.
    pub fn reset(&mut self) {
        self.home = None;
        self.loaded_since = None;
        self.calm_since = None;
    }

    pub fn home(&self) -> Option<usize> {
        self.home
    }

    /// Décision. `cur` : barreau actif ; `below` : barreaux plus rapides, du plus proche au plus
    /// rapide ; `above` : barreau juste au-dessus (vers le haut de l'échelle) ; `pending` :
    /// messages reçus en attente, en cours ou différés ; `parallel` : traductions menées de front.
    #[allow(clippy::too_many_arguments)]
    pub fn decide(&mut self, cur: Rung, below: &[Rung], above: Option<Rung>, pending: usize, parallel: usize, combat: bool, now: Instant) -> Switch {
        let par = parallel.max(1) as f64;
        let rate = self.rate(now);
        let l = self.latency_of(cur).max(0.05);
        let drain = |lat: f64| pending as f64 * lat / par;
        let loaded = drain(l) >= DOWN_BACKLOG || rate * l / par > 1.0;
        self.loaded_since = if loaded { self.loaded_since.or(Some(now)) } else { None };
        let calm = pending <= 1 && above.is_none_or(|a| rate * self.latency_of(a) / par <= UP_MARGIN);
        self.calm_since = if calm { self.calm_since.or(Some(now)) } else { None };
        let since = self.switched.map(|t| now.saturating_duration_since(t));
        if combat || since.is_some_and(|d| d < MIN_STAY) {
            return Switch::Stay;
        }
        if let (Some(t), false) = (self.loaded_since, below.is_empty()) {
            if now.saturating_duration_since(t) >= DOWN_FOR {
                // Premier barreau qui viderait le lot à temps, sinon le plus rapide.
                let target = below
                    .iter()
                    .find(|r| {
                        let lat = self.latency_of(**r);
                        drain(lat) < DOWN_BACKLOG && rate * lat / par <= 1.0
                    })
                    .unwrap_or(below.last().unwrap());
                self.home.get_or_insert(cur.pos);
                self.switched = Some(now);
                self.loaded_since = None;
                self.calm_since = None;
                return Switch::Down(target.pos);
            }
        }
        if let (Some(a), Some(t), Some(_)) = (above, self.calm_since, self.home) {
            if now.saturating_duration_since(t) >= UP_FOR && since.is_none_or(|d| d >= MIN_STAY_UP) {
                self.switched = Some(now);
                self.calm_since = None;
                if Some(a.pos) == self.home {
                    self.home = None;
                }
                return Switch::Up(a.pos);
            }
        }
        Switch::Stay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    // Échelle d'essai : E4B (0) 1,6 s, 4B (1) 1,1 s, E2B (2) 0,8 s, 1B (3) 0,6 s.
    const LADDER: [Rung; 4] =
        [Rung { pos: 0, latency: 1.6 }, Rung { pos: 1, latency: 1.1 }, Rung { pos: 2, latency: 0.8 }, Rung { pos: 3, latency: 0.6 }];

    #[test]
    fn a_burst_jumps_straight_to_the_rung_that_keeps_up_then_climbs_back_one_by_one() {
        let mut c = Charge::new();
        let t0 = Instant::now();
        // Chat calme sur E4B : rien ne bouge.
        for k in 0..10 {
            c.arrival(ms(t0, k * 3000));
            assert_eq!(c.decide(LADDER[0], &LADDER[1..], None, 0, 2, false, ms(t0, k * 3000)), Switch::Stay);
        }
        // Rafale : 9 messages en attente (7,2 s de travail sur E4B) ; 1,5 s plus tard, descente
        // directe au premier barreau qui vide le lot en moins de 3 s : 1B (9 × 0,6 / 2 = 2,7 s).
        let t1 = 30_000;
        for k in 0..9 {
            c.arrival(ms(t0, t1 + k * 50));
        }
        assert_eq!(c.decide(LADDER[0], &LADDER[1..], None, 9, 2, false, ms(t0, t1 + 500)), Switch::Stay, "pas tout de suite");
        assert_eq!(c.decide(LADDER[0], &LADDER[1..], None, 9, 2, false, ms(t0, t1 + 2100)), Switch::Down(3));
        assert_eq!(c.home(), Some(0));
        // Lot vidé, calme : remontée d'un barreau (E2B) après 15 s au moins et 12 s de calme,
        // une fois la fenêtre du débit passée.
        let mut t = t1 + 2100;
        let mut got = Vec::new();
        let mut cur = 3usize;
        while t < t1 + 200_000 {
            t += 500;
            let above = if cur > 0 { Some(LADDER[cur - 1]) } else { None };
            match c.decide(LADDER[cur], &LADDER[cur + 1..], above, 0, 2, false, ms(t0, t)) {
                Switch::Up(p) => {
                    got.push((p, t - t1));
                    cur = p;
                }
                Switch::Down(p) => panic!("descente inattendue vers {p}"),
                Switch::Stay => {}
            }
        }
        assert_eq!(got.iter().map(|g| g.0).collect::<Vec<_>>(), vec![2, 1, 0], "{got:?}");
        assert!(got.windows(2).all(|w| w[1].1 - w[0].1 >= 15_000), "{got:?}");
        assert_eq!(c.home(), None, "revenu en haut de l'échelle");
    }

    #[test]
    fn a_moderate_load_goes_down_one_rung_only() {
        // 4 messages en attente sur E4B (3,2 s) : le 4B (2,2 s) suffit.
        let mut c = Charge::new();
        let t0 = Instant::now();
        assert_eq!(c.decide(LADDER[0], &LADDER[1..], None, 4, 2, false, t0), Switch::Stay);
        assert_eq!(c.decide(LADDER[0], &LADDER[1..], None, 4, 2, false, ms(t0, 1600)), Switch::Down(1));
    }

    #[test]
    fn never_in_combat_and_not_without_a_faster_model() {
        let mut c = Charge::new();
        let t0 = Instant::now();
        assert_eq!(c.decide(LADDER[0], &LADDER[1..], None, 20, 2, true, t0), Switch::Stay);
        assert_eq!(c.decide(LADDER[0], &LADDER[1..], None, 20, 2, true, ms(t0, 5000)), Switch::Stay, "en combat");
        assert_eq!(c.decide(LADDER[3], &[], Some(LADDER[2]), 20, 2, false, ms(t0, 9000)), Switch::Stay, "pas de modèle plus rapide");
    }

    #[test]
    fn more_messages_per_second_than_the_model_translates_is_a_load() {
        // High lent à 3 s par message, 2 de front : 0,67 message par seconde au plus. 1 par
        // seconde : il ne suit pas, même avec un lot court.
        let high = [Rung { pos: 0, latency: 3.0 }, Rung { pos: 1, latency: 2.0 }, Rung { pos: 2, latency: 1.1 }];
        let mut c = Charge::new();
        let t0 = Instant::now();
        for k in 0..=15 {
            c.arrival(ms(t0, k * 1000));
        }
        assert_eq!(c.decide(high[0], &high[1..], None, 1, 2, false, ms(t0, 15_000)), Switch::Stay);
        // Débit sur la fenêtre (0,93 par seconde) : le 9B à 2 s (0,93) suit, il suffit.
        assert_eq!(c.decide(high[0], &high[1..], None, 1, 2, false, ms(t0, 16_600)), Switch::Down(1));
    }

    #[test]
    fn the_rung_above_comes_back_only_if_it_can_keep_up() {
        let mut c = Charge::new();
        let t0 = Instant::now();
        let _ = c.decide(LADDER[0], &LADDER[1..], None, 30, 2, false, t0);
        assert_eq!(c.decide(LADDER[0], &LADDER[1..], None, 30, 2, false, ms(t0, 1600)), Switch::Down(3));
        // Sur le 1B : lot vide mais 1 message par seconde ; E2B (0,8 s, 2 de front : 0,4) suit,
        // le 4B (0,55) aussi, E4B (0,8) non : on s'arrête au 4B.
        let mut cur = 3usize;
        let mut t = 2000u64;
        while t < 300_000 {
            c.arrival(ms(t0, t));
            let above = if cur > 0 { Some(LADDER[cur - 1]) } else { None };
            if let Switch::Up(p) = c.decide(LADDER[cur], &LADDER[cur + 1..], above, 0, 2, false, ms(t0, t)) {
                cur = p;
            }
            t += 1000;
        }
        assert_eq!(cur, 1);
    }
}
