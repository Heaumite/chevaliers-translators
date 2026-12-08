//! Décodeur en direct : statistiques du test S1, affichage du chat relayé (S2), envoi traduit
//! (S3) et chat miroir (S5) : descriptions des fenêtres de chat -> images posées sur le jeu.
//!
//! Traduction réelle (0.9) : chaque message reçu, et depuis la 0.11 chaque message du joueur, est
//! rangé dans sa langue (`lang.rs`) ; s'il n'est pas dans la langue du client, il est traduit
//! (`engine.rs`) et le chat miroir l'affiche « [DE] traduction » à sa place.
//!
//! Envoi traduit (0.11) : Maj+Entrée envoie le texte du joueur ; l'addon rouvre la boîte de
//! saisie, vide, sur le même canal, et le signale ; la traduction y est alors collée puis envoyée
//! (Ctrl+V et Entrée simulés par `run`, avec l'accord du joueur, seulement à ce moment-là). Les
//! brouillons (texte en cours de frappe) sont traduits d'avance. Trad:AUTO : langue du
//! destinataire d'un chuchotement, sinon langue majoritaire des derniers messages du canal (si
//! c'est celle du client, rien à traduire), sinon l'anglais.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::decode::{Decoded, Image};
use crate::engine::{Ask, Event, Priority, Translator};
use crate::lang::{self, Detected, Speakers};
use crate::mirror::{self, Mirror, Update};
use crate::proto::{
    self, DecodeError, FRAME_CHAT, FRAME_MADV, FRAME_MLINE, FRAME_MVIEW, FRAME_NOTE, FRAME_OCCLUDE, FRAME_PERF,
    FRAME_PING, FRAME_RETARGET, FRAME_SEND, FRAME_STATE, FRAME_TEST, STATE_CANCEL, STATE_READY, STATE_SENT,
};

/// D'où viennent les polices du chat miroir.
#[derive(Clone, Debug)]
pub enum FontSource {
    /// Archives du jeu (avec cache local) : `--wow` et `--flavor`.
    Game { wow: PathBuf, flavor: String },
    /// Un fichier imposé pour toutes les fenêtres (harnais de test).
    File(PathBuf),
    /// Polices de secours seulement.
    None,
}

#[derive(Default)]
struct TestStats {
    seen: Vec<bool>,
    unique: usize,
    max_seq: u16,
    mismatched: usize,
    payload_bytes: usize,
    first: Option<Instant>,
    last: Option<Instant>,
    geometry: Option<(usize, usize)>,
}

struct Assembly {
    parts: Vec<Option<Vec<u8>>>,
    chan: u8,
    started: Instant,
}

/// Traduction en cours.
enum Pending {
    /// Message reçu : son texte d'origine (repéré dans les lignes du miroir), son expéditeur et
    /// sa langue.
    Received { body: String, sender: String, src: &'static str, late: bool },
    /// Texte du joueur : brouillon pendant la frappe, ou envoi (Maj+Entrée). `sends` : envois qui
    /// attendent cette traduction ; `key` : cible, canal, destinataire et texte.
    Own { key: String, text: String, src: &'static str, tgt: &'static str, sends: Vec<u16> },
    /// Ligne protégée lue à l'écran (0.18.0) : son empreinte et sa langue.
    Ocr { sig: u64, src: &'static str },
}

/// Envoi traduit en cours (Maj+Entrée).
struct SendJob {
    text: String,
    tgt: &'static str,
    /// Texte à coller : la traduction, ou le texte d'origine s'il n'y a rien à traduire.
    paste: Option<String>,
    /// Boîte de saisie rouverte, vide, prête pour le collage (trame de l'addon).
    ready: Option<Instant>,
    created: Instant,
    pasted: bool,
}

/// Envoi traduit collé : quand le message revient dans le chat, il s'affiche dans la langue du
/// joueur (son texte d'origine), précédé de l'acronyme de la langue d'envoi.
struct Sent {
    paste: String,
    source: String,
    tgt: &'static str,
    at: Instant,
}

/// Un envoi dont la traduction n'est pas collée dans ce délai est abandonné (l'addon remet le
/// texte d'origine dans la boîte un peu après).
pub const SEND_DEADLINE: Duration = Duration::from_secs(5);
/// Le joueur tient encore Maj ou Entrée après Maj+Entrée : on lui laisse ce temps pour les
/// relâcher (0.16.4 : 1,5 s, Entrée comprise ; avant 0,6 s, Maj seulement).
const SHIFT_GRACE: Duration = Duration::from_millis(1500);
/// Langue d'envoi choisie d'un clic sur un acronyme du chat (0.16.4) : gardée ce temps après le
/// clic tant qu'aucun envoi ne l'a utilisée, puis ce temps-là après chaque envoi.
const CLICKED_LANG_FOR: Duration = Duration::from_secs(600);
/// Trad:AUTO sur un canal (0.17.1) : un message dans une autre langue que celle du joueur, de
/// moins de 5 min, donne la langue de la réponse même si d'autres ont parlé sa langue depuis.
const FOREIGN_FOR: f64 = 300.0;
const CLICKED_LANG_AFTER_SEND: Duration = Duration::from_secs(60);
/// Les brouillons d'une même boîte se remplacent dans la file du traducteur.
const DRAFT_GROUP: u64 = 1;

#[derive(Default, Debug)]
pub struct TrStats {
    pub received: usize,
    pub foreign: usize,
    pub neutral: usize,
    pub translated: usize,
    pub cached: usize,
    pub failed: usize,
    pub sent: usize,
}

/// Traduction réelle branchée sur le chat.
pub struct Tr {
    engine: Box<dyn Translator>,
    /// Langue du client de WoW : celle du joueur.
    pub client: &'static str,
    speakers: Speakers,
    /// Langues vues récemment par canal (code de canal du protocole), pour Trad:AUTO.
    /// Langues vues par portée : canal, et zone pour les canaux géographiques et la proximité.
    seen: HashMap<(u8, u16), VecDeque<(&'static str, Instant)>>,
    /// Zone actuelle (carte du jeu) et canaux numérotés géographiques (Général, Commerce...).
    pub zone: u16,
    pub geo: std::collections::HashSet<u8>,
    pending: HashMap<u64, Pending>,
    /// Traductions des brouillons : (clé, traduction, moment).
    drafts: VecDeque<(String, String, Instant)>,
    sent: VecDeque<Sent>,
    pub stats: TrStats,
    /// Traduire aussi les messages du joueur (0.11 : oui par défaut).
    pub own_too: bool,
    /// Passages des lignes du jeu déjà examinés (0.18.0) : une ligne redécrite n'est pas
    /// redemandée.
    game_asked: VecDeque<String>,
    /// Durées des dernières traductions de messages reçus (secondes), avec le modèle actif.
    lat: VecDeque<f64>,
    /// Modèle actif pour lequel `lat` est mesuré (0.16.6 : remis à zéro au changement de modèle)
    /// et durée retenue pour lui lors des parties précédentes.
    lat_model: Option<String>,
    prior: Option<f64>,
    /// Traductions faites avec ce modèle depuis son chargement : les premières sont plus lentes.
    lat_count: usize,
    /// Langue d'envoi choisie d'un clic sur un acronyme « [XX] » du chat, et fin de validité
    /// (0.16.4) : elle remplace Trad:AUTO.
    clicked: Option<(&'static str, Instant)>,
}

impl Tr {
    /// Budget d'attente de l'affichage pour une traduction demandée maintenant : le temps de
    /// traduction réellement observé (médiane récente, allongée si la file est chargée). La ligne
    /// patiente ce temps-là dans le miroir, puis s'affiche telle quelle si la traduction tarde.
    /// Ainsi l'attente d'affichage suit la vitesse du modèle (équilibre traduction/affichage,
    /// 0.14.8) : modèle rapide, chat vif ; modèle plus lourd, court délai, toujours sans trou.
    /// 0.16.6 : sans mesure encore pour le modèle actif (début de partie, modèle changé), la durée
    /// retenue pour lui lors des parties précédentes ; les tout premiers messages, plus lents (le
    /// modèle se met en route), ont un peu plus de marge ; ensuite la traduction se fait en temps
    /// masqué (le message suivant est traduit pendant que le premier s'affiche).
    fn budget(&self) -> Duration {
        let waiting = self.pending.values().filter(|p| matches!(p, Pending::Received { .. })).count();
        budget_for(&self.lat.iter().copied().collect::<Vec<_>>(), self.prior, self.lat_count, waiting)
    }

    /// Modèle actif (annoncé par le moteur) : mesures remises à zéro s'il a changé, durée retenue
    /// pour lui reprise.
    fn follow_model(&mut self) {
        let Some(active) = active_model() else { return };
        if self.lat_model.as_deref() == Some(active.as_str()) {
            return;
        }
        self.remember_latency();
        self.lat.clear();
        self.lat_count = 0;
        self.prior = latency_store()[&active].as_f64();
        self.lat_model = Some(active);
    }

    /// Durée médiane retenue pour le modèle mesuré (au moins 5 traductions).
    fn remember_latency(&self) {
        let (Some(model), true) = (self.lat_model.as_ref(), self.lat.len() >= 5) else { return };
        let mut l: Vec<f64> = self.lat.iter().copied().collect();
        l.sort_by(|a, b| a.total_cmp(b));
        let mut store = latency_store();
        store[model.as_str()] = serde_json::json!((l[l.len() / 2] * 100.0).round() / 100.0);
        let _ = std::fs::write(latency_path(), serde_json::to_vec_pretty(&store).unwrap_or_default());
    }
}

/// Budget d'attente de l'affichage (logique pure, testée) : médiane des mesures du modèle actif
/// (3 au moins), sinon la durée retenue pour lui, sinon 1 s ; marge de moitié pour ses 3 premières
/// traductions ; allongé si plusieurs messages attendent déjà.
pub fn budget_for(lat: &[f64], prior: Option<f64>, count: usize, waiting: usize) -> Duration {
    let mut l = lat.to_vec();
    l.sort_by(|a, b| a.total_cmp(b));
    let med = if l.len() >= 3 { l[l.len() / 2] } else { prior.unwrap_or_else(|| l.last().copied().unwrap_or(1.0)) };
    let warm = if count < 3 { 1.5 } else { 1.0 };
    let eta = ((waiting / crate::engine::PARALLEL) as f64 + 1.0) * med * warm;
    Duration::from_secs_f64(eta.clamp(0.4, mirror::HOLD_MAX.as_secs_f64()))
}

/// Modèle actif annoncé par le moteur (« SalamandraTA 7B v3 sur la carte graphique »), partagé
/// par toutes les fenêtres de WoW (0.16.6).
static ACTIVE_MODEL: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn active_model() -> Option<String> {
    ACTIVE_MODEL.lock().ok().and_then(|m| m.clone())
}

fn set_active_model(label: &str) {
    let name = label.split(" (étape").next().unwrap_or(label).trim().to_string();
    if let Ok(mut m) = ACTIVE_MODEL.lock() {
        *m = Some(name);
    }
}

fn latency_path() -> std::path::PathBuf {
    crate::fonts::cache_root().join("latences.json")
}

/// Durées médianes retenues par modèle (secondes par message reçu).
fn latency_store() -> serde_json::Value {
    std::fs::read(latency_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| serde_json::json!({}))
}

/// Codes de canal (protocole) d'un type de chat de WoW, pour Trad:AUTO ; `target` : numéro du
/// canal pour CHANNEL (chaque canal numéroté a sa langue majoritaire).
fn channel_codes(chat_type: &str, target: &str) -> Vec<u8> {
    match chat_type {
        "SAY" | "EMOTE" => vec![1, 15],
        "YELL" => vec![2, 1],
        "WHISPER" => vec![3, 4],
        "BN_WHISPER" => vec![16, 17],
        "PARTY" | "PARTY_LEADER" => vec![5, 6],
        "RAID" | "RAID_LEADER" | "RAID_WARNING" => vec![7, 8, 9],
        "GUILD" | "GUILD_DISCORD" => vec![10, 18],
        "OFFICER" => vec![11],
        "INSTANCE_CHAT" | "INSTANCE_CHAT_LEADER" => vec![12, 13],
        "COMMUNITIES_CHANNEL" => vec![19],
        "CHANNEL" => match target.trim().parse::<u8>() {
            Ok(n) if (1..=63).contains(&n) => vec![proto::CHANNEL_NUMBERED + n],
            // Canal sans numéro connu : tous les canaux numérotés.
            _ => (14..=14).chain(proto::CHANNEL_NUMBERED + 1..=127).collect(),
        },
        _ => Vec::new(),
    }
}

/// Panneau du bilan d'un combat : traductions des messages reçus pendant le verrouillage du chat
/// (les 12 derniers).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn digest_rows(items: &[(String, String)]) -> Vec<crate::panel::Row> {
    let mut rows = vec![crate::panel::Row {
        text: format!("Pendant le combat : {} message(s) traduit(s)", items.len()),
        color: crate::panel::TITLE,
        title: true,
    }];
    let skip = items.len().saturating_sub(12);
    if skip > 0 {
        rows.push(crate::panel::Row { text: format!("(… {skip} plus anciens)"), color: crate::panel::DIM, title: false });
    }
    for (who, text) in &items[skip..] {
        let name = who.split('-').next().unwrap_or(who);
        rows.push(crate::panel::Row { text: format!("{name} : {text}"), color: crate::panel::TEXT, title: false });
    }
    rows.push(crate::panel::Row { text: "Texte d'origine dans le chat (lignes reçues pendant le combat).".into(), color: crate::panel::DIM, title: false });
    rows
}

/// Nom de joueur comparable : minuscules, sans le royaume.
fn player_key(name: &str) -> String {
    name.split('-').next().unwrap_or(name).trim().to_lowercase()
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Tr {
    pub fn new(engine: Box<dyn Translator>, client: &'static str) -> Tr {
        Tr {
            engine,
            client,
            speakers: Speakers::default(),
            seen: HashMap::new(),
            zone: 0,
            geo: std::collections::HashSet::new(),
            pending: HashMap::new(),
            drafts: VecDeque::new(),
            sent: VecDeque::new(),
            stats: TrStats::default(),
            lat: VecDeque::new(),
            lat_model: None,
            prior: None,
            lat_count: 0,
            own_too: true,
            game_asked: VecDeque::new(),
            clicked: None,
        }
    }

    /// Clic sur l'acronyme d'une langue dans le chat : elle devient la langue de l'envoi en
    /// Trad:AUTO (0.16.4).
    pub fn click_lang(&mut self, l: &'static str, now: Instant) {
        self.clicked = Some((l, now + CLICKED_LANG_FOR));
    }

    /// Langue des messages d'un joueur (« Nom » ou « Nom-Royaume »), si on en a lu.
    pub fn speaker_lang(&self, who: &str) -> Option<&'static str> {
        self.speakers.language_of(&player_key(who))
    }

    /// Langue choisie d'un clic, encore valable.
    pub fn clicked_lang(&self, now: Instant) -> Option<&'static str> {
        self.clicked.filter(|(_, until)| now < *until).map(|(l, _)| l)
    }

    /// Langue cible d'un message du joueur. `dest` : « AUTO » ou un code (Trad:XX). Renvoie la
    /// langue du client quand l'interlocuteur la parle (rien à traduire).
    pub fn target(&self, dest: &str, chat_type: &str, target: &str, now: Instant) -> Option<&'static str> {
        let d = dest.to_lowercase();
        if d != "auto" && !d.is_empty() {
            return lang::LANGS.iter().find(|l| **l == d).copied();
        }
        if let Some(l) = self.clicked_lang(now) {
            return Some(l);
        }
        if chat_type == "WHISPER" || chat_type == "BN_WHISPER" {
            if let Some(l) = self.speakers.language_of(&player_key(target)) {
                return Some(l);
            }
        }
        let codes = channel_codes(chat_type, target);
        // Un interlocuteur étranger de ces 5 dernières minutes l'emporte sur ceux qui parlent la
        // langue du joueur entre-temps (0.17.1 : « quelqu'un d'autre parle entre deux » faisait
        // passer la réponse dans la langue du joueur, sans traduction).
        self.majority(&codes, now, FOREIGN_FOR, true)
            .or_else(|| self.majority(&codes, now, 900.0, false))
            .or((self.client != "en").then_some("en"))
    }

    /// Langue majoritaire des messages vus ces `within` dernières secondes sur ces canaux
    /// (`foreign` : sans ceux dans la langue du joueur) ; les plus récents comptent davantage
    /// (poids divisé par deux chaque minute, 0.16.4 ; avant toutes les 5 min : la langue d'un
    /// nouvel interlocuteur mettait longtemps à l'emporter).
    fn majority(&self, codes: &[u8], now: Instant, within: f64, foreign: bool) -> Option<&'static str> {
        let mut w: HashMap<&'static str, f64> = HashMap::new();
        for c in codes {
            for (l, t) in self.seen.get(&self.scope(*c)).into_iter().flatten() {
                let age = now.saturating_duration_since(*t).as_secs_f64();
                if age < within && !(foreign && *l == self.client) {
                    *w.entry(l).or_default() += 0.5f64.powf(age / 60.0);
                }
            }
        }
        w.into_iter().max_by(|a, b| a.1.total_cmp(&b.1).then(b.0.cmp(a.0))).map(|(l, _)| l)
    }

    /// Portée d'un canal (0.13.3) : un canal géographique (Général, Commerce, Défense locale...)
    /// et la proximité (Dire, Crier, émotes) valent pour la zone en cours, les autres partout.
    fn scope(&self, chan: u8) -> (u8, u16) {
        let local = matches!(chan, 1 | 2 | 15)
            || (chan > proto::CHANNEL_NUMBERED && self.geo.contains(&(chan - proto::CHANNEL_NUMBERED)));
        (chan, if local { self.zone } else { 0 })
    }

    fn note_seen(&mut self, chan: u8, l: &'static str, now: Instant) {
        let key = self.scope(chan);
        let q = self.seen.entry(key).or_default();
        q.push_back((l, now));
        while q.len() > 40 {
            q.pop_front();
        }
    }
}

/// Trames du bandeau reçues et manquées (d'après leurs numéros de séquence), par périodes de 30 s
/// (0.12.3) : une trame manquée est un message ou une ligne du miroir perdus jusqu'au renvoi.
#[derive(Default)]
struct BandStats {
    seqs: Vec<u16>,
    since: Option<Instant>,
    total: usize,
    total_missed: usize,
}

impl BandStats {
    fn note(&mut self, seq: u16, now: Instant) {
        self.since.get_or_insert(now);
        self.seqs.push(seq);
    }

    /// Bilan de la période (reçues, manquées), remis à zéro.
    fn take(&mut self) -> (usize, usize) {
        self.since = None;
        let Some(&first) = self.seqs.first() else { return (0, 0) };
        // Numéros relatifs au premier ; ceux d'avant (file prioritaire passée devant) sont ignorés.
        let mut rel: Vec<u16> = self.seqs.iter().map(|s| s.wrapping_sub(first)).filter(|r| *r < 30000).collect();
        self.seqs.clear();
        rel.sort_unstable();
        rel.dedup();
        let got = rel.len();
        let span = rel.last().map_or(0, |m| *m as usize + 1);
        let missed = span.saturating_sub(got);
        self.total += span;
        self.total_missed += missed;
        (got, missed)
    }
}

/// Ligne du miroir qui cite des messages relayés (« \x1DXXXX\x1D », numéro en hexadécimal,
/// 0.12.3) : texte rétabli. `None` si un message cité n'est pas arrivé.
fn resolve_cites(text: &str, bodies: &HashMap<u16, (String, Instant)>) -> Option<String> {
    let mut out = String::with_capacity(text.len() + 128);
    let mut rest = text;
    while let Some(a) = rest.find('\u{1D}') {
        out.push_str(&rest[..a]);
        let after = &rest[a + 1..];
        let b = after.find('\u{1D}')?;
        let id = u16::from_str_radix(&after[..b], 16).ok()?;
        out.push_str(&bodies.get(&id)?.0);
        rest = &after[b + 1..];
    }
    out.push_str(rest);
    Some(out)
}

pub struct Live {
    /// Numéro du jeu traduit (0.15 : plusieurs fenêtres de WoW à la fois ; 0 pour un seul).
    pub game: usize,
    /// Lecture à l'écran des lignes protégées en combat (0.18.0).
    pub ocr: crate::ocr::Reader,
    /// Contexte du joueur (addon 0.13.3) : 1 combat, 2 instance, 4 raid, 8 absent, 16 chat
    /// verrouillé.
    pub ctx: u8,
    /// Numéro des réglages graphiques de WoW donné par l'addon (0.14.2).
    pub gfx: u8,
    /// Traductions des messages reçus pendant le combat, montrées d'un bloc après : (expéditeur,
    /// traduction) et dernier ajout.
    pub digest: Vec<(String, String)>,
    pub digest_at: Option<Instant>,
    /// Modèle supérieur proposé (0.14) et panneau déjà montré ; réponse du joueur reçue.
    pub proposal: Option<crate::conseil::Proposal>,
    pub proposal_shown: bool,
    pub proposal_answered: bool,
    cmd_nonces: VecDeque<String>,
    test: TestStats,
    band: BandStats,
    addons: Option<PathBuf>,
    errors: HashMap<DecodeError, usize>,
    last_key: Option<(u8, u16, usize)>,
    last_err: Option<DecodeError>,
    /// Bandeau absent de l'image depuis ce moment (écran de chargement, choix du personnage,
    /// interface masquée ; 0.17.1).
    nosync_since: Option<Instant>,
    idle_since: Instant,
    polls: usize,
    frames_seen: usize,
    chats: HashMap<(u8, u16), Assembly>,
    chats_lost: usize,
    last_progress: Instant,
    mirror: Option<Mirror>,
    font_source: FontSource,
    mirror_hint: bool,
    last_perf: Instant,
    tr: Option<Tr>,
    /// Envois traduits en cours (numéro de demande de l'addon).
    sends: HashMap<u16, SendJob>,
    old_addon_hint: bool,
    /// Langue du royaume de l'expéditeur du message en cours (0.17.7).
    realm_hint: Option<&'static str>,
    occluded: bool,
    occluded_said: Option<Instant>,
    /// Dernier signe de vie de l'addon (chat miroir actif) ; `None` : addon sans signe de vie.
    pub last_alive: Option<Instant>,
    /// Images par seconde du jeu (addon 0.18.0, trame de vie ; 0 : inconnues) : cadence du dessin.
    pub game_fps: u8,
    /// Langue choisie par un clic droit sur un pseudo (0.17.0), à annoncer sur le jeu.
    lang_toast: Option<&'static str>,
    /// Notifications pour le jeu (titre, détail) : changement de modèle (0.16.6).
    pub notices: Vec<(String, String)>,
    /// Modèles déjà prêts dans cette session (le premier n'est pas annoncé sur le jeu).
    readies: usize,
    /// Dernier signe d'un addon qui attend l'application (lancée après la connexion : /reload).
    pub waiting_at: Option<Instant>,
    /// Messages relayés récents, par numéro : les lignes du miroir les citent (0.12.3).
    bodies: HashMap<u16, (String, Instant)>,
    /// Session de l'addon (4e octet du signe de vie, addon 0.17.1).
    addon_session: Option<u8>,
    /// Lignes qui citaient un message jamais arrivé (attendent leur renvoi complet).
    cites_lost: usize,
    icons_seen: usize,
    /// Premières bulles de dialogue reçues (dit une fois au journal).
    bubbles_said: Option<Instant>,
}

impl Default for Live {
    fn default() -> Self {
        Self::new(None)
    }
}

impl Live {
    /// `addons` : dossier AddOns de la version du jeu (fichier de présence de l'application).
    pub fn new(addons: Option<PathBuf>) -> Self {
        let now = Instant::now();
        Live {
            game: 0,
            test: TestStats {
                seen: vec![false; 65536],
                ..Default::default()
            },
            band: BandStats::default(),
            addons,
            errors: HashMap::new(),
            last_key: None,
            last_err: None,
            nosync_since: None,
            idle_since: now,
            polls: 0,
            frames_seen: 0,
            chats: HashMap::new(),
            chats_lost: 0,
            last_progress: now,
            mirror: None,
            font_source: FontSource::None,
            mirror_hint: false,
            last_perf: now.checked_sub(Duration::from_secs(60)).unwrap_or(now),
            tr: None,
            sends: HashMap::new(),
            old_addon_hint: false,
            realm_hint: None,
            occluded: false,
            occluded_said: None,
            last_alive: None,
            game_fps: 0,
            lang_toast: None,
            notices: Vec::new(),
            readies: 0,
            ctx: 0,
            gfx: 0,
            digest: Vec::new(),
            digest_at: None,
            ocr: crate::ocr::Reader::new(),
            proposal: None,
            proposal_shown: false,
            proposal_answered: false,
            cmd_nonces: VecDeque::new(),
            waiting_at: None,
            bodies: HashMap::new(),
            addon_session: None,
            cites_lost: 0,
            icons_seen: 0,
            bubbles_said: None,
        }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn addons_dir(&self) -> Option<&PathBuf> {
        self.addons.as_ref()
    }

    /// Branche la traduction réelle (messages reçus, messages du joueur et Maj+Entrée).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn enable_translation(&mut self, engine: Box<dyn Translator>, client: &'static str, own_too: bool) {
        let mut t = Tr::new(engine, client);
        t.own_too = own_too;
        // Langues établies des joueurs, gardées d'une session à l'autre (0.17.7).
        if !cfg!(test) {
            t.speakers.attach_file(crate::fonts::cache_root().join("langues-joueurs.tsv"));
        }
        self.tr = Some(t);
    }

    #[allow(dead_code)]
    pub fn translation(&self) -> Option<&Tr> {
        self.tr.as_ref()
    }

    /// Active le chat miroir (polices de secours chargées tout de suite).
    pub fn enable_mirror(&mut self, source: FontSource, demo: bool, opts: mirror::RenderOpts) {
        let mut m = Mirror::new();
        m.demo = demo;
        m.opts = opts;
        for (name, data) in crate::fonts::fallback_fonts() {
            if let Err(e) = m.book.add_fallback(&name, data) {
                crate::say!("[miroir] police de secours {e}");
            }
        }
        crate::say!(
            "Chat miroir : prêt (polices de secours : {}).",
            {
                let n = m.book.fallback_names();
                if n.is_empty() { "aucune".to_string() } else { n.join(", ") }
            }
        );
        self.mirror = Some(m);
        // Icônes (rang de qualité, marques de raid...) lues dans les archives du jeu.
        if let FontSource::Game { wow, flavor } = &source {
            crate::icons::start(wow.clone(), flavor.clone());
        }
        self.font_source = source;
    }

    /// Tout redessiner (retour au premier plan de WoW).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn mirror_redraw(&mut self) {
        if let Some(m) = self.mirror.as_mut() {
            m.redraw_all();
        }
    }

    /// Fenêtre d'une autre application devant WoW (gauche, haut, droite, bas en pixels du bureau ;
    /// `origin` : coin bas-gauche de la zone de jeu) : le miroir ne dessine rien dessous. `None` :
    /// WoW actif.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn window_over(&mut self, r: Option<(i32, i32, i32, i32)>, origin: (i32, i32)) {
        if let Some(m) = self.mirror.as_mut() {
            m.set_window_occluder(r.map(|(l, t, rr, b)| (l - origin.0, origin.1 - b, rr - l, b - t)));
        }
    }

    /// Clic sur une icône de copie : texte à mettre dans le presse-papiers (la ligne affiche une
    /// coche un instant).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn copy_at(&mut self, frame: u8, x: i32, y: i32, now: Instant) -> Option<String> {
        let m = self.mirror.as_mut()?;
        let (line, text) = m.hit(frame, x, y)?;
        m.mark_copied(line, now);
        Some(text)
    }

    /// Clic droit sur le pseudo d'un joueur (0.17.0) : la langue de ses messages devient celle de
    /// l'envoi traduit en Trad:AUTO. Rien si on ne l'a pas encore lu.
    pub fn lang_of_player(&mut self, who: &str, now: Instant) -> Option<&'static str> {
        let Some(tr) = self.tr.as_mut() else {
            crate::say!("[S3] clic droit sur {who} : traduction inactive");
            return None;
        };
        match tr.speaker_lang(who) {
            Some(l) => {
                tr.click_lang(l, now);
                crate::say!("[S3] langue de l'envoi traduit : {} (clic droit sur {who} ; Trad:AUTO la prend jusqu'à 60 s après ton dernier envoi)", l.to_uppercase());
                Some(l)
            }
            None => {
                crate::say!("[S3] clic droit sur {who} : sa langue n'est pas encore connue (aucun message lu de lui)");
                None
            }
        }
    }

    /// Langue choisie par un clic droit sur un pseudo, à annoncer sur le jeu (une fois).
    #[cfg_attr(not(windows), allow(dead_code))]
    /// Bandeau absent de l'image depuis au moins 0,3 s, après un premier contact avec l'addon
    /// (0.17.1) : écran de chargement ou interface masquée ; rien n'est dessiné sur le jeu (avant :
    /// 1,2 s sans signe de vie, le chat restait visible sur l'écran de chargement).
    pub fn banner_gone(&self, now: Instant) -> bool {
        self.last_alive.is_some() && self.nosync_since.is_some_and(|t| now.saturating_duration_since(t) >= BANNER_GONE)
    }

    pub fn take_lang_toast(&mut self) -> Option<&'static str> {
        self.lang_toast.take()
    }

    /// Clic sur l'acronyme d'une langue (« [DE] ») d'une ligne du chat (0.16.4) : langue de
    /// l'envoi traduit en Trad:AUTO. Renvoie la langue choisie.
    pub fn lang_at(&mut self, frame: u8, x: i32, y: i32, now: Instant) -> Option<&'static str> {
        let l = self.mirror.as_ref()?.hit_lang(frame, x, y)?;
        let tr = self.tr.as_mut()?;
        tr.click_lang(l, now);
        crate::say!("[S3] langue de l'envoi traduit : {} (clic sur son acronyme dans le chat ; Trad:AUTO la prend jusqu'à 60 s après ton dernier envoi)", l.to_uppercase());
        Some(l)
    }

    /// Images à poser ou cacher (à appeler une trentaine de fois par seconde).
    pub fn mirror_tick(&mut self, now: Instant) -> Vec<Update> {
        let Some(m) = self.mirror.as_mut() else {
            return Vec::new();
        };
        for path in m.fonts_needed() {
            let loaded = match &self.font_source {
                FontSource::Game { wow, flavor } => crate::fonts::load_game_font(wow, flavor, &path),
                FontSource::File(f) => std::fs::read(f)
                    .map(|d| (d, format!("fichier imposé {}", f.display())))
                    .map_err(|e| format!("{} : {e}", f.display())),
                FontSource::None => Err("aucun dossier WoW indiqué (--wow, --flavor)".into()),
            };
            let data = match loaded {
                Ok((d, how)) => {
                    crate::say!("[miroir] police {path} : {how}");
                    Some(d)
                }
                Err(e) => {
                    crate::say!("[miroir] police {path} indisponible ({e}) : police de secours");
                    None
                }
            };
            if let Err(e) = m.book.set_primary(&path, data) {
                crate::say!("[miroir] police {path} illisible ({e}) : police de secours");
                let _ = m.book.set_primary(&path, None);
            }
        }
        m.tick(now)
    }

    /// Traite une capture ; renvoie vrai si une nouvelle trame a été lue.
    pub fn feed(&mut self, img: &Image) -> bool {
        self.feed_result(crate::decode::decode(img), Instant::now())
    }

    /// Rien de neuf à l'écran : traductions terminées et nettoyage seulement.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn idle(&mut self, now: Instant) {
        self.housekeeping(now);
    }

    /// Résultat d'une capture décodée (fil de capture, 0.12.3).
    pub fn feed_result(&mut self, r: Result<Decoded, DecodeError>, now: Instant) -> bool {
        self.polls += 1;
        let fresh = match r {
            Ok(d) => {
                self.last_err = None;
                self.idle_since = now;
                // Bandeau revenu après une absence (0.17.1) : l'écran de chargement le recouvrait
                // entièrement, il est donc fini, même si sa fin n'a pas été signalée (trame peinte
                // sous l'écran de chargement) ; le chat traduit revient aussitôt.
                if let Some(t) = self.nosync_since.take() {
                    let gap = now.saturating_duration_since(t);
                    if gap >= BANNER_GONE && self.ctx & crate::engine::CTX_LOADING != 0 {
                        self.ctx &= !crate::engine::CTX_LOADING;
                        crate::engine::set_context_of(self.game, self.ctx);
                        crate::say!("[contexte] fin de l'écran de chargement (bandeau revenu)");
                    }
                    // Plus de 2 s sans bandeau (chargement) : les bulles d'avant ne sont plus à
                    // leur place, même si le début du chargement n'a pas été vu.
                    if gap >= Duration::from_secs(2) {
                        if let Some(m) = self.mirror.as_mut() {
                            m.bubbles.reset(now);
                        }
                    }
                }
                self.on_frame(d, now)
            }
            Err(DecodeError::NoSync) => {
                self.last_err = None;
                self.nosync_since.get_or_insert(now);
                false
            }
            Err(e) => {
                // Une même trame illisible reste affichée plusieurs captures : on ne la compte qu'une fois.
                if self.last_err != Some(e) {
                    *self.errors.entry(e).or_default() += 1;
                }
                self.last_err = Some(e);
                self.idle_since = now;
                false
            }
        };
        self.housekeeping(now);
        fresh
    }

    fn on_frame(&mut self, d: Decoded, now: Instant) -> bool {
        let f = &d.frame;
        let key = (f.ftype, f.seq, f.payload.len());
        if self.last_key == Some(key) {
            // Bandeau immobile (addon 0.13.3) : la même trame encore à l'écran est un signe de vie.
            if f.ftype == crate::proto::FRAME_ALIVE && f.payload.first() == Some(&0) {
                self.waiting_at = Some(now);
            } else if f.ftype != FRAME_TEST && self.last_alive.is_some() {
                self.last_alive = Some(now);
            }
            return false;
        }
        self.last_key = Some(key);
        self.frames_seen += 1;
        if f.ftype != FRAME_TEST {
            self.band.note(f.seq, now);
            // Toute trame de l'addon est un signe de vie (0.12.3) : sous un chat très actif, la file
            // du bandeau ne se vide plus et le signe de vie dédié ne passait plus (miroir caché).
            let beacon = f.ftype == crate::proto::FRAME_ALIVE && f.payload.first() == Some(&0);
            if self.last_alive.is_some() && !beacon {
                self.last_alive = Some(now);
            }
        }
        match f.ftype {
            FRAME_TEST => {
                let t = &mut self.test;
                t.first.get_or_insert(now);
                t.last = Some(now);
                t.geometry = Some((d.geometry.block, d.geometry.cols));
                let maxp = proto::capacity(d.geometry.cols).2;
                if f.payload != proto::test_payload(f.seq, maxp) {
                    t.mismatched += 1;
                }
                if !t.seen[f.seq as usize] {
                    t.seen[f.seq as usize] = true;
                    t.unique += 1;
                    t.payload_bytes += f.payload.len();
                }
                t.max_seq = t.max_seq.max(f.seq);
            }
            FRAME_CHAT | FRAME_SEND | FRAME_MLINE | crate::proto::FRAME_LATE => self.on_fragment(f.ftype, &f.payload, now),
            FRAME_MVIEW => self.on_view(&f.payload, now),
            FRAME_MADV => {
                if let Some(m) = self.mirror.as_mut() {
                    match m.on_measures(&f.payload) {
                        Ok(s) => {
                            crate::say!("[miroir] mesure du jeu : {s}");
                            if f.payload.get(3).is_some_and(|k| *k != 0) {
                                if let Some(l) = m.layout_summary(f.payload[0]) {
                                    crate::say!("[miroir] mise en page ChatFrame{} : {l}", f.payload[0]);
                                }
                            }
                        }
                        Err(e) => crate::say!("[miroir] mesures ignorées : {e}"),
                    }
                }
            }
            FRAME_STATE => self.on_state(&f.payload, now),
            FRAME_OCCLUDE => {
                if let Some(m) = self.mirror.as_mut() {
                    let n = f.payload.first().copied().unwrap_or(0) as usize;
                    // Une ligne par passage de « rien » à « quelque chose » sur le chat, pas plus
                    // d'une toutes les 10 s (les bulles d'aide vont et viennent).
                    if m.set_occluders(&f.payload)
                        && (n > 0) != self.occluded
                        && self.occluded_said.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(10))
                    {
                        self.occluded_said = Some(now);
                        crate::say!(
                            "[miroir] {}",
                            if n > 0 { format!("{n} menu(s), bulle(s) ou fenêtre(s) du jeu sur le chat : le miroir s'efface dessous") } else { "plus rien sur le chat".into() }
                        );
                    }
                    self.occluded = n > 0;
                }
            }
            crate::proto::FRAME_BUBBLE => match mirror::bulles::parse(&f.payload) {
                Ok((list, font)) => {
                    if let Some(m) = self.mirror.as_mut() {
                        let n = list.len();
                        // Texte du message relayé ; sinon (message manqué) celui envoyé avec la
                        // bulle (addon 0.16.3).
                        let texts = mirror::bulles::texts(&f.payload, n);
                        let styles = mirror::bulles::styles(&f.payload, n);
                        let list: Vec<_> = list
                            .into_iter()
                            .zip(texts)
                            .zip(styles)
                            .map(|((mut s, text), style)| {
                                let body = self.bodies.get(&s.id).map(|(b, _)| b.clone()).or(text);
                                s.style = style;
                                (s, body)
                            })
                            .collect();
                        if n > 0 && self.bubbles_said.is_none() {
                            self.bubbles_said = Some(now);
                            crate::say!("[bulles] {n} bulle(s) de dialogue au-dessus des joueurs : traduction posée dessus");
                        }
                        m.on_bubbles(list, font, now);
                    }
                }
                Err(e) => crate::say!("[bulles] trame illisible : {e}"),
            },
            FRAME_NOTE => crate::say!("[addon] {}", String::from_utf8_lossy(&f.payload)),
            crate::proto::FRAME_ICON => match crate::icons::on_frame(&f.payload) {
                Ok(s) => {
                    self.icons_seen += 1;
                    if self.icons_seen <= 20 {
                        crate::say!("[icône] {s}");
                    }
                }
                Err(e) => crate::say!("[icône] trame illisible : {e}"),
            },
            FRAME_RETARGET => {
                if !self.old_addon_hint {
                    self.old_addon_hint = true;
                    crate::say!("[S3] trame d'un addon antérieur à la 0.11 : relance l'application (elle met l'addon à jour), puis redémarre WoW");
                }
            }
            FRAME_PING => crate::say!("[ping] {}", String::from_utf8_lossy(&f.payload)),
            // [1] : chat miroir actif ; [0] : traduction en attente (application absente à la connexion).
            crate::proto::FRAME_ALIVE => match f.payload.first() {
                Some(0) => self.waiting_at = Some(now),
                _ => {
                    self.last_alive = Some(now);
                    // Contexte du joueur (combat, instance, absence) : les bascules de modèle et le
                    // bilan du combat attendent la fin du combat.
                    if let Some(&c) = f.payload.get(1) {
                        if c != self.ctx {
                            let names = [(1, "combat"), (2, "instance"), (4, "raid"), (8, "absent"), (16, "chat verrouillé"), (32, "écran de chargement")]
                                .iter()
                                .filter(|(b, _)| c & b != 0)
                                .map(|(_, n)| *n)
                                .collect::<Vec<_>>()
                                .join(", ");
                            crate::say!("[contexte] {}", if names.is_empty() { "en jeu, rien de particulier" } else { names.as_str() });
                        }
                        // Écran de chargement (0.17.0) : les bulles d'avant ne sont plus à leur place.
                        if c & crate::engine::CTX_LOADING != 0 && self.ctx & crate::engine::CTX_LOADING == 0 {
                            if let Some(m) = self.mirror.as_mut() {
                                m.bubbles.reset(now);
                            }
                        }
                        self.ctx = c;
                        crate::engine::set_context_of(self.game, c);
                    }
                    // Session de l'addon (0.17.1) : changée à chaque /reload ou reconnexion ;
                    // les numéros de ligne du miroir et des messages repartent du début.
                    if let Some(&s) = f.payload.get(3) {
                        if self.addon_session.is_some_and(|old| old != s) {
                            crate::say!("[miroir] addon rechargé (/reload ou reconnexion) : lignes de la session précédente oubliées");
                            if let Some(m) = self.mirror.as_mut() {
                                m.forget_lines();
                            }
                            self.bodies.clear();
                        }
                        self.addon_session = Some(s);
                    }
                    // Réglages graphiques de WoW (addon 0.14.2) : numéro changé à chaque réglage
                    // modifié ; le moteur réévalue la place du modèle dans la mémoire vidéo.
                    if let Some(&v) = f.payload.get(4) {
                        self.game_fps = v;
                    }
                    if let Some(&g) = f.payload.get(2) {
                        if g != self.gfx && g != 0 {
                            crate::say!("[contexte] réglages graphiques de WoW modifiés");
                        }
                        self.gfx = g;
                        crate::engine::set_gfx_of(self.game, g);
                    }
                }
            },
            crate::proto::FRAME_ZONE if f.payload.len() >= 2 => {
                if let Some(tr) = self.tr.as_mut() {
                    tr.zone = u16::from_be_bytes([f.payload[0], f.payload[1]]);
                    tr.geo = f.payload[2..].iter().copied().collect();
                }
            }
            crate::proto::FRAME_CMD => {
                let t = String::from_utf8_lossy(&f.payload).to_string();
                // La demande part trois fois avec un numéro : comptée une fois.
                if !self.cmd_nonces.contains(&t) {
                    self.cmd_nonces.push_back(t.clone());
                    if self.cmd_nonces.len() > 20 {
                        self.cmd_nonces.pop_front();
                    }
                    let what = t.split('\t').next().unwrap_or_default().to_string();
                    crate::say!("[demande] {what}");
                    match what.as_str() {
                        "monter" => {
                            crate::engine::post(crate::engine::Control::Accept);
                            self.proposal_answered = true;
                        }
                        "non" => {
                            crate::engine::post(crate::engine::Control::Refuse);
                            self.proposal_answered = true;
                        }
                        // Clic droit sur le pseudo d'un joueur dans le chat (addon 0.17.0) : sa
                        // langue devient celle de l'envoi traduit en Trad:AUTO.
                        w if w.starts_with("langue ") => {
                            let who = w["langue ".len()..].trim().to_string();
                            if let Some(l) = self.lang_of_player(&who, now) {
                                self.lang_toast = Some(l);
                            }
                        }
                        _ => {}
                    }
                }
            }
            FRAME_PERF => {
                // Deux mesures par seconde : une ligne toutes les 10 s suffit.
                if let Some(p) = crate::fps::parse_perf(&f.payload) {
                    if now.duration_since(self.last_perf) >= Duration::from_secs(10) {
                        self.last_perf = now;
                        match p.worst_ms {
                            Some(w) => crate::say!("[perf] {:.1} images/s, plus longue image {w:.0} ms", p.fps),
                            None => crate::say!("[perf] {:.1} images/s", p.fps),
                        }
                    }
                }
            }
            other => crate::say!("[trame de type inconnu {other}]"),
        }
        true
    }

    fn on_fragment(&mut self, ftype: u8, p: &[u8], now: Instant) {
        if p.len() < 5 || p[2] == 0 || p[3] == 0 || p[2] > p[3] {
            return;
        }
        let id = u16::from_be_bytes([p[0], p[1]]);
        let (part, count, chan) = (p[2] as usize, p[3] as usize, p[4]);
        let a = self.chats.entry((ftype, id)).or_insert_with(|| Assembly {
            parts: vec![None; count],
            chan,
            started: now,
        });
        if a.parts.len() != count {
            *a = Assembly {
                parts: vec![None; count],
                chan,
                started: now,
            };
        }
        a.parts[part - 1] = Some(p[5..].to_vec());
        if a.parts.iter().all(Option::is_some) {
            let a = self.chats.remove(&(ftype, id)).unwrap();
            let body: Vec<u8> = a.parts.into_iter().flatten().flatten().collect();
            let text = String::from_utf8_lossy(&body).into_owned();
            if ftype == FRAME_SEND {
                self.on_send_request(id, &text);
            } else if ftype == FRAME_MLINE {
                // Message cité par son numéro : texte rétabli ; sinon la ligne attend son renvoi.
                let text = if text.contains('\u{1D}') {
                    match resolve_cites(&text, &self.bodies) {
                        Some(t) => t,
                        None => {
                            self.cites_lost += 1;
                            return;
                        }
                    }
                } else {
                    text
                };
                let mut game_seg = None;
                if let Some(m) = self.mirror.as_mut() {
                    // Lignes du jeu (bit de poids fort, addon 0.14.5) : pas recopiées au journal ;
                    // 0.18.0 : traduites elles aussi si elles sont dans une autre langue que celle
                    // du client (message d'un addon, par exemple).
                    if m.on_line(id, &text) {
                        if a.chan & 0x80 == 0 {
                            crate::say!("[miroir {}] {}", a.chan, mirror::plain(&mirror::parse_line_body(&text).text));
                        } else {
                            game_seg = mirror::text_segment(&mirror::parse_line_body(&text).text);
                        }
                    }
                }
                if let Some(seg) = game_seg {
                    self.on_game_line(seg, now);
                }
            } else {
                let (sender, msg) = text.split_once('\u{1F}').unwrap_or(("?", &text));
                // Numéro du royaume de l'expéditeur (addon 0.17.7) : langue probable du joueur.
                let (sender, realm) = crate::royaumes::split_sender(sender);
                self.realm_hint = realm.and_then(crate::royaumes::language);
                self.bodies.insert(id, (msg.to_string(), now));
                // Bit de poids fort : message du joueur lui-même (addon 0.9).
                let own = a.chan & 0x80 != 0 || a.chan == 4 || a.chan == 17;
                let chan = a.chan & 0x7F;
                // Canal numéroté : son numéro dans le jeu (/2 Débutants, /4 Services...).
                if chan > proto::CHANNEL_NUMBERED {
                    crate::say!("[Canal {}] {}: {}", chan - proto::CHANNEL_NUMBERED, sender, msg);
                } else {
                    crate::say!("[{}] {}: {}", proto::channel_name(chan), sender, msg);
                }
                if let Some(m) = self.mirror.as_mut() {
                    m.note_chat(msg, sender, now);
                }
                if ftype == crate::proto::FRAME_LATE {
                    self.on_received_at(chan, sender, msg, now, false, true);
                } else if own {
                    self.on_own(chan, sender, msg, now);
                } else {
                    self.on_received(chan, sender, msg, now, false);
                }
            }
        }
    }

    fn on_view(&mut self, p: &[u8], now: Instant) {
        let Some(m) = self.mirror.as_mut() else {
            if !self.mirror_hint {
                self.mirror_hint = true;
                crate::say!("[miroir] description de fenêtre reçue, mais le chat miroir est coupé dans ce décodeur");
            }
            return;
        };
        match mirror::parse_view(p, now) {
            Err(e) => crate::say!("[miroir] description illisible : {e}"),
            Ok(v) => {
                if let Some(v) = m.on_view(v) {
                    if v.flags & mirror::FLAG_VISIBLE == 0 {
                        crate::say!("[miroir] ChatFrame{} : caché", v.frame);
                    } else {
                        crate::say!(
                            "[miroir] ChatFrame{} : {}x{} px en ({}, {}), {} {:.1} px, ligne {:.1} px, ombre {:.1},{:.1}, {} lignes{}{}{}{}{}",
                            v.frame,
                            v.width,
                            v.height,
                            v.left,
                            v.bottom,
                            v.font_path,
                            v.font_px,
                            v.line_h,
                            v.shadow.0,
                            v.shadow.1,
                            v.lines.len(),
                            if v.flags & mirror::FLAG_CALAGE != 0 { ", calage" } else { "" },
                            if v.flags & mirror::FLAG_OFFICIAL != 0 { ", texte officiel (verrouillage ou ligne secrète)" } else { "" },
                            if v.flags & mirror::FLAG_TRUNC != 0 { ", liste tronquée" } else { "" },
                            if v.flags & mirror::FLAG_COVER != 0 { ", dispositif télévision (texte du jeu recouvert)" } else { "" },
                            {
                                let taller = v.height_delta.iter().filter(|d| d.is_some_and(|d| d > 1.0)).count();
                                if taller > 0 { format!(", {taller} ligne(s) plus haute(s) chez WoW (icônes)") } else { String::new() }
                            },
                        );
                    }
                }
            }
        }
    }

    /// Demande S3 : « s|b\x1Flangue\x1Fcible\x1Fcanal\x1Fdestinataire\x1Ftexte » ; « s » : envoi
    /// (Maj+Entrée), « b » : brouillon pendant la frappe.
    fn on_send_request(&mut self, id: u16, body: &str) {
        let f: Vec<&str> = body.splitn(6, '\u{1F}').collect();
        if f.len() != 6 {
            crate::say!("[S3] demande {id} mal formée");
            return;
        }
        let draft = match f[0] {
            "s" => false,
            k if k.starts_with('b') && k[1..].chars().all(|c| c.is_ascii_digit()) => true,
            _ => {
                if !self.old_addon_hint {
                    self.old_addon_hint = true;
                    crate::say!("[S3] demande d'un addon antérieur à la 0.11 : relance l'application (elle met l'addon à jour), puis redémarre WoW");
                }
                return;
            }
        };
        let (dest, chan, target, text) = (f[2], f[3], f[4], f[5]);
        let now = Instant::now();
        let to = if target.is_empty() { String::new() } else { format!(" à {target}") };
        let what = if draft { "brouillon" } else { "envoi" };
        let sends = &mut self.sends;
        if !draft {
            sends.insert(
                id,
                SendJob { text: text.to_string(), tgt: "", paste: None, ready: None, created: now, pasted: false },
            );
        }
        let Some(tr) = self.tr.as_mut() else {
            // Sans traduction réelle (démonstration) : « [→XX] texte ».
            if draft {
                crate::say!("[S3] brouillon {id} ({chan}{to}) : {text}");
            }
            if let Some(j) = sends.get_mut(&id) {
                let t = crate::translate::translate(text, dest);
                crate::say!("[S3] envoi {id} ({chan}{to}) : {text}\n     traduction simulée : {t}");
                j.paste = Some(t);
                j.tgt = "en";
            }
            return;
        };
        // Le joueur écrit d'ordinaire dans la langue du client ; s'il écrit nettement dans une
        // autre, c'est celle-là.
        let src = match lang::detect_for(text, tr.client) {
            Detected::Lang(l, c) if c >= 0.3 => l,
            _ => tr.client,
        };
        let auto = dest.eq_ignore_ascii_case("auto");
        let how = match (auto, tr.clicked_lang(now)) {
            (true, Some(_)) => "Trad:AUTO, langue choisie d'un clic sur son acronyme",
            (true, None) => "Trad:AUTO",
            (false, _) => "Trad choisi",
        };
        let chosen = tr.target(dest, chan, target, now);
        // Envoi avec la langue choisie d'un clic : elle reste une minute de plus.
        if let (true, false, Some((l, until))) = (auto, draft, tr.clicked) {
            if Some(l) == chosen && now < until {
                tr.clicked = Some((l, now + CLICKED_LANG_AFTER_SEND));
            }
        }
        match chosen {
            Some(tgt) if tgt != src => {
                // Clé du brouillon : la langue visée elle-même (un clic sur un acronyme la change
                // sans changer Trad:AUTO).
                let key = format!("{tgt}\u{1F}{chan}\u{1F}{target}\u{1F}{text}");
                let job = sends.get_mut(&id);
                // Brouillon déjà traduit : rien à refaire.
                if let Some(t) = tr.drafts.iter().find(|(k, _, _)| *k == key).map(|(_, t, _)| t.clone()) {
                    if let Some(j) = job {
                        crate::say!("[S3] envoi {id} ({chan}{to}) : {text} - {} → {} ({how}), brouillon déjà traduit : {t}", src.to_uppercase(), tgt.to_uppercase());
                        j.paste = Some(t);
                        j.tgt = tgt;
                        tr.stats.sent += 1;
                    }
                    return;
                }
                // Brouillon de ce texte en cours de traduction : l'envoi l'attend.
                let running = tr.pending.values_mut().find_map(|p| match p {
                    Pending::Own { key: k, sends: s, .. } if *k == key => Some(s),
                    _ => None,
                });
                if let Some(waiting) = running {
                    if let Some(j) = job {
                        waiting.push(id);
                        j.tgt = tgt;
                        crate::say!("[S3] envoi {id} ({chan}{to}) : {text} - {} → {} ({how}), brouillon en cours de traduction", src.to_uppercase(), tgt.to_uppercase());
                    }
                    return;
                }
                let ask = Ask {
                    text: text.to_string(),
                    src,
                    tgt,
                    priority: if draft { Priority::Draft } else { Priority::Send },
                    group: draft.then_some(DRAFT_GROUP),
                    game: 0,
                };
                let n = tr.engine.submit(ask);
                tr.pending.insert(
                    n,
                    Pending::Own { key, text: text.to_string(), src, tgt, sends: if draft { Vec::new() } else { vec![id] } },
                );
                if let Some(j) = job {
                    j.tgt = tgt;
                }
                crate::say!("[S3] {what} {id} ({chan}{to}) : {text} - {} → {} ({how})", src.to_uppercase(), tgt.to_uppercase());
            }
            other => {
                crate::say!(
                    "[S3] {what} {id} ({chan}{to}) : {text} - pas de traduction ({})",
                    match other {
                        Some(_) => "déjà dans la langue visée",
                        None => "langue du destinataire inconnue",
                    }
                );
                if let Some(j) = sends.get_mut(&id) {
                    j.paste = Some(text.to_string());
                    j.tgt = src;
                }
            }
        }
    }

    /// Trame d'état de l'envoi traduit.
    fn on_state(&mut self, p: &[u8], now: Instant) {
        if p.len() < 3 {
            return;
        }
        let id = u16::from_be_bytes([p[1], p[2]]);
        match p[0] {
            STATE_READY => {
                if let Some(j) = self.sends.get_mut(&id) {
                    j.ready.get_or_insert(now);
                }
            }
            STATE_CANCEL => {
                if let Some(j) = self.sends.remove(&id) {
                    if !j.pasted {
                        crate::say!("[S3] envoi {id} annulé dans le jeu");
                    }
                }
            }
            STATE_SENT => {
                if self.sends.remove(&id).is_some() {
                    crate::say!("[S3] envoi {id} parti");
                }
            }
            _ => {}
        }
    }

    /// Envois dont la traduction est à coller maintenant : traduction prête, boîte de saisie prête,
    /// Maj relâchée (ou attendue 0,6 s). Chacun n'est rendu qu'une fois.
    pub fn sends_due(&mut self, now: Instant, shift_held: bool) -> Vec<(u16, String)> {
        let mut out = Vec::new();
        let mut late = Vec::new();
        let mut ids: Vec<u16> = self.sends.keys().copied().collect();
        ids.sort_unstable();
        for id in ids {
            let j = self.sends.get_mut(&id).unwrap();
            let age = now.saturating_duration_since(j.created);
            if j.pasted {
                if age > Duration::from_secs(30) {
                    late.push((id, false));
                }
                continue;
            }
            if age > SEND_DEADLINE {
                late.push((id, true));
                continue;
            }
            let (Some(p), Some(r)) = (&j.paste, j.ready) else { continue };
            if shift_held && now.saturating_duration_since(r) < SHIFT_GRACE {
                continue;
            }
            j.pasted = true;
            out.push((id, p.clone()));
        }
        // Envois collés : de quoi reconnaître le message quand il revient dans le chat.
        if let Some(tr) = self.tr.as_mut() {
            for (id, p) in &out {
                if let Some(j) = self.sends.get(id) {
                    if *p != j.text {
                        tr.sent.push_front(Sent { paste: p.clone(), source: j.text.clone(), tgt: j.tgt, at: now });
                        tr.sent.truncate(20);
                    }
                }
            }
        }
        // Liens d'objets : collés sous forme de repères, remis par l'addon avant l'envoi.
        for (id, p) in out.iter_mut() {
            if let Some(j) = self.sends.get(id) {
                *p = crate::translate::paste_form(p, &j.text);
            }
        }
        for (id, report) in late {
            if let Some(j) = self.sends.remove(&id) {
                if report {
                    crate::say!(
                        "[S3] envoi {id} : {} - {}, abandonné : le texte d'origine revient dans la boîte",
                        j.text,
                        if j.paste.is_none() { "traduction pas prête à temps" } else { "boîte de saisie pas prête à temps" }
                    );
                }
            }
        }
        out
    }

    /// Message du joueur : un envoi traduit qui revient s'affiche avec son texte d'origine ; le
    /// reste est traité comme un message reçu (écrit dans une autre langue que celle du client :
    /// traduit, avec l'acronyme de sa langue).
    fn on_own(&mut self, chan: u8, sender: &str, msg: &str, now: Instant) {
        let Some(tr) = self.tr.as_mut() else {
            if let Some(m) = self.mirror.as_mut() {
                m.settle(msg, now);
            }
            return;
        };
        // Gardé 2 min : un chuchotement à soi-même revient deux fois (envoyé, reçu).
        tr.sent.retain(|s| now.saturating_duration_since(s.at) < Duration::from_secs(120));
        if let Some(s) = tr.sent.iter().find(|s| s.paste.trim() == msg.trim()) {
            if let Some(m) = self.mirror.as_mut() {
                if s.tgt != tr.client && !s.tgt.is_empty() {
                    m.set_translation(msg, sender, &format!("[{}] {}", s.tgt.to_uppercase(), s.source), now);
                } else {
                    m.settle(msg, now);
                }
            }
            return;
        }
        if !tr.own_too {
            if let Some(m) = self.mirror.as_mut() {
                m.settle(msg, now);
            }
            return;
        }
        self.on_received(chan, sender, msg, now, true);
    }

    /// Lignes protégées à lire à l'écran (0.18.0) : traduction active et chat traduit affiché.
    pub fn ocr_slots(&self) -> Vec<(u8, usize, i32, i32, i32, i32)> {
        match (&self.tr, &self.mirror) {
            (Some(_), Some(m)) => m.secret_slots(),
            _ => Vec::new(),
        }
    }

    /// Lecture revenue de la reconnaissance (0.18.0) : traduite comme un message reçu si elle est
    /// dans une autre langue que celle du client.
    pub fn ocr_read(&mut self, sig: u64, text: Option<String>, now: Instant) {
        let Some(tr) = self.tr.as_mut() else { return };
        let client = tr.client;
        let foreign = |m: &str| match crate::lang::detect_for(m, client) {
            Detected::Lang(l, c) if l != client && c >= GAME_LINE_SURE => Some(l),
            _ => None,
        };
        if let Some((message, l)) = self.ocr.read(sig, text, &foreign, now) {
            tr.follow_model();
            let job = tr.engine.submit(Ask { text: message, src: l, tgt: client, priority: Priority::Received, group: None, game: 0 });
            tr.pending.insert(job, Pending::Ocr { sig, src: l });
            self.ocr.asked(sig);
        }
    }

    /// Plaques des lignes lues à l'écran, d'après leurs dernières captures (0.18.0).
    pub fn ocr_refresh(&mut self, slots: &[(u8, usize, i32, i32, i32, i32)]) {
        let alive: std::collections::HashSet<(u8, usize)> = slots.iter().map(|s| (s.0, s.1)).collect();
        self.ocr.retain_places(&|f, li| alive.contains(&(f, li)));
        let Some(m) = self.mirror.as_mut() else { return };
        let mut frames: HashMap<u8, HashMap<usize, mirror::LineText>> = HashMap::new();
        for &(f, li, ..) in slots {
            let e = frames.entry(f).or_default();
            if let Some((text, color)) = self.ocr.overlay(f, li) {
                e.insert(li, mirror::LineText { color, text });
            }
        }
        for (f, map) in frames {
            m.set_ocr(f, map);
        }
    }

    /// Passage d'une ligne du jeu (0.18.0) : tout ce qui s'affiche dans le chat est traduit dans
    /// la langue du client, avec l'acronyme de sa langue d'origine (« [EN] ... »). Seulement s'il
    /// est nettement dans une autre langue (les lignes du jeu sont d'ordinaire dans la langue du
    /// client).
    fn on_game_line(&mut self, seg: String, now: Instant) {
        let Some(tr) = self.tr.as_mut() else { return };
        if tr.game_asked.iter().any(|s| *s == seg) {
            return;
        }
        tr.game_asked.push_front(seg.clone());
        tr.game_asked.truncate(300);
        let client = tr.client;
        let Detected::Lang(l, conf) = crate::lang::detect_for(&seg, client) else { return };
        if l == client || conf < GAME_LINE_SURE {
            return;
        }
        tr.follow_model();
        let until = now + tr.budget();
        if let Some(m) = self.mirror.as_mut() {
            m.hold(&seg, "", until);
        }
        let job = tr.engine.submit(Ask { text: seg.clone(), src: l, tgt: client, priority: Priority::Received, group: None, game: 0 });
        tr.pending.insert(job, Pending::Received { body: seg, sender: String::new(), src: l, late: false });
    }

    /// Message d'un joueur (ou du joueur lui-même, `own`) : langue, puis traduction s'il n'est pas
    /// dans la langue du client.
    fn on_received(&mut self, chan: u8, sender: &str, msg: &str, now: Instant, own: bool) {
        self.on_received_at(chan, sender, msg, now, own, false)
    }

    /// `late` : message reçu pendant le combat, relayé après ; sa traduction rejoint le bilan du
    /// combat (ses lignes, encore secrètes, restent celles de WoW).
    fn on_received_at(&mut self, chan: u8, sender: &str, msg: &str, now: Instant, own: bool, late: bool) {
        let Some(tr) = self.tr.as_mut() else { return };
        tr.stats.received += 1;
        let client = tr.client;
        let realm = self.realm_hint.take();
        let d = tr.speakers.observe_with(&player_key(sender), msg, client, realm);
        let foreign = match d {
            Detected::Lang(l, _) => {
                // Trad:AUTO : la langue des autres compte toujours ; celle du joueur seulement
                // quand il écrit lui-même dans une autre langue que la sienne.
                if !own || l != client {
                    tr.note_seen(chan, l, now);
                }
                if l != client {
                    tr.stats.foreign += 1;
                    Some(l)
                } else {
                    None
                }
            }
            Detected::Neutral => {
                tr.stats.neutral += 1;
                None
            }
        };
        // Tout message dans une autre langue que celle du client est traduit (règle du 09/11/2026).
        // La ligne attend sa traduction dans le miroir (elle s'affichera d'un coup, traduite) si
        // elle peut être prête à temps ; sinon elle s'affiche tout de suite et la traduction la
        // remplace à son arrivée.
        tr.follow_model();
        let until = now + tr.budget();
        match (foreign, self.mirror.as_mut()) {
            (Some(l), Some(m)) if !late => {
                // La ligne patiente le temps d'une traduction, puis s'affiche telle quelle : jamais
                // de trou, et la traduction la remplace à son arrivée (0.14.8).
                m.hold(msg, sender, until);
                let job = tr.engine.submit(Ask { text: msg.to_string(), src: l, tgt: client, priority: Priority::Received, group: None, game: 0 });
                tr.pending.insert(job, Pending::Received { body: msg.to_string(), sender: sender.to_string(), src: l, late });
            }
            (Some(l), m) => {
                // Message protégé devenu lisible (bilan de fin de combat, 0.18.0) : déjà lu à
                // l'écran et traduit, cette traduction s'affiche tout de suite ; celle du vrai
                // texte la remplace à son arrivée.
                if let (Some(shown), Some(m)) = (self.ocr.translation_for(msg), m) {
                    m.set_translation(msg, sender, &shown, now);
                }
                let job = tr.engine.submit(Ask { text: msg.to_string(), src: l, tgt: client, priority: Priority::Received, group: None, game: 0 });
                tr.pending.insert(job, Pending::Received { body: msg.to_string(), sender: sender.to_string(), src: l, late });
            }
            (None, Some(m)) => m.settle(msg, now),
            (None, None) => {}
        }
    }

    /// Traductions terminées, et état du moteur.
    fn poll_translations(&mut self) {
        let Some(tr) = self.tr.as_mut() else { return };
        let now = Instant::now();
        let events = tr.engine.poll();
        let mut ready: Vec<(u16, String)> = Vec::new();
        let mut failed: Vec<u16> = Vec::new();
        for e in events {
            match e {
                Event::Status(s) => {
                    crate::say!("[traduction] {s}");
                    if let Some(label) = s.strip_prefix("prêt : ") {
                        self.readies += 1;
                        set_active_model(label);
                    } else if let Some(label) = s.strip_prefix("prêt (bascule automatique) : ") {
                        // Bascule selon la charge ou la langue (0.18.0) : modèle actif à jour, sans avis.
                        set_active_model(label);
                    }
                    if let Some(n) = model_notice(&s, self.readies) {
                        self.notices.push(n);
                    }
                }
                Event::Propose(p) => {
                    crate::say!("[proposition] {} {} : panneau sur le jeu hors combat", p.model.name, p.place.label());
                    self.proposal = Some(p);
                    self.proposal_shown = false;
                }
                Event::Deferred { id } => {
                    // Différé (0.18.0) : la ligne s'affiche telle quelle ; la traduction viendra la
                    // remplacer (la demande reste en cours).
                    if let (Some(Pending::Received { body, .. }), Some(m)) = (tr.pending.get(&id), self.mirror.as_mut()) {
                        m.settle(body, now);
                    }
                }
                Event::Done { id, result, secs, cached } => match (tr.pending.remove(&id), result) {
                    (Some(Pending::Received { body, sender, src, late }), Ok(t)) => {
                        tr.stats.translated += 1;
                        if cached {
                            tr.stats.cached += 1;
                        } else {
                            tr.lat.push_back(secs);
                            tr.lat_count += 1;
                            if tr.lat.len() > 20 {
                                tr.lat.pop_front();
                            }
                            // Durée retenue pour ce modèle (prochaines parties), toutes les 10.
                            if tr.lat_count % 10 == 0 {
                                tr.remember_latency();
                            }
                        }
                        let shown = format!("[{}] {t}", src.to_uppercase());
                        crate::say!(
                            "[trad {} → {}{}] {t}",
                            src.to_uppercase(),
                            tr.client.to_uppercase(),
                            if cached { ", déjà traduit".to_string() } else { format!(", {secs:.1} s").replace('.', ",") }
                        );
                        if let Some(m) = self.mirror.as_mut() {
                            m.set_translation(&body, &sender, &shown, now);
                        }
                        if late {
                            self.digest.push((sender.clone(), shown.clone()));
                            self.digest_at = Some(now);
                        }
                    }
                    (Some(Pending::Received { body, .. }), Err(e)) => {
                        tr.stats.failed += 1;
                        if e != "trop ancien" {
                            crate::say!("[trad] échec : {e} (message laissé tel quel)");
                        }
                        if let Some(m) = self.mirror.as_mut() {
                            m.settle(&body, now);
                        }
                    }
                    (Some(Pending::Own { key, src, tgt, sends, .. }), Ok(t)) => {
                        let t = crate::translate::truncate_utf8(&t, crate::translate::MAX_CHAT_BYTES);
                        crate::say!(
                            "     {} : {} → {} prête en {secs:.1} s : {t}",
                            if sends.is_empty() { "brouillon".to_string() } else { format!("envoi {}", sends.iter().map(|s| s.to_string()).collect::<Vec<_>>().join(", ")) },
                            src.to_uppercase(),
                            tgt.to_uppercase()
                        );
                        tr.drafts.retain(|(k, _, _)| *k != key);
                        tr.drafts.push_front((key, t.clone(), now));
                        tr.drafts.truncate(30);
                        tr.stats.sent += sends.len();
                        ready.extend(sends.into_iter().map(|s| (s, t.clone())));
                    }
                    (Some(Pending::Own { key, text, src, tgt, sends }), Err(e)) => {
                        if sends.is_empty() {
                            continue;
                        }
                        if e == "remplacé" {
                            // Brouillon écarté par un plus récent alors qu'un envoi l'attendait.
                            let n = tr.engine.submit(Ask { text: text.clone(), src, tgt, priority: Priority::Send, group: None, game: 0 });
                            tr.pending.insert(n, Pending::Own { key, text, src, tgt, sends });
                        } else {
                            crate::say!("     traduction impossible ({e}) : le texte d'origine revient dans la boîte");
                            failed.extend(sends);
                        }
                    }
                    (Some(Pending::Ocr { sig, src }), r) => {
                        // Ligne lue à l'écran (0.18.0) : plaque posée à la prochaine lecture.
                        match r {
                            Ok(t) => {
                                crate::say!("[écran {} → {}] {t}", src.to_uppercase(), tr.client.to_uppercase());
                                self.ocr.done(sig, Some(format!("[{}] {t}", src.to_uppercase())));
                            }
                            Err(_) => self.ocr.done(sig, None),
                        }
                    }
                    (None, _) => {}
                },
            }
        }
        for (id, t) in ready {
            if let Some(j) = self.sends.get_mut(&id) {
                j.paste = Some(t);
            }
        }
        for id in failed {
            self.sends.remove(&id);
        }
    }

    fn housekeeping(&mut self, now: Instant) {
        self.poll_translations();
        if let Some(tr) = self.tr.as_mut() {
            tr.drafts.retain(|(_, _, t)| now.saturating_duration_since(*t) < Duration::from_secs(600));
        }
        let before = self.chats.len();
        self.chats
            .retain(|_, a| now.duration_since(a.started) < Duration::from_secs(10));
        self.chats_lost += before - self.chats.len();
        self.bodies.retain(|_, (_, t)| now.saturating_duration_since(*t) < Duration::from_secs(60));
        if self.band.since.is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_secs(30)) {
            let (got, missed) = self.band.take();
            if missed > 0 {
                crate::say!(
                    "[bandeau] {missed} trame(s) manquée(s) sur {} en 30 s ({}) : messages ou lignes perdus jusqu'au prochain renvoi",
                    got + missed,
                    format!("{:.1} %", 100.0 * missed as f64 / (got + missed) as f64).replace('.', ",")
                );
            }
        }

        if self.test.unique > 0 {
            if now.duration_since(self.idle_since) > Duration::from_secs(3) {
                self.print_summary();
                self.test = TestStats {
                    seen: vec![false; 65536],
                    ..Default::default()
                };
                self.errors.clear();
                self.frames_seen = 0;
                self.polls = 0;
            } else if now.duration_since(self.last_progress) > Duration::from_secs(2) {
                self.last_progress = now;
                crate::say!(
                    "  ... {} trames de test reçues (dernière n°{})",
                    self.test.unique, self.test.max_seq
                );
            }
        }
    }

    pub fn print_summary(&self) {
        let t = &self.test;
        let expected = t.max_seq as usize + 1;
        let secs = match (t.first, t.last) {
            (Some(a), Some(b)) => b.duration_since(a).as_secs_f64().max(0.001),
            _ => 0.001,
        };
        crate::say!("==== Résultat du test S1 ====");
        if let Some((b, c)) = t.geometry {
            crate::say!(
                "  Bandeau : blocs de {b} px, {c} colonnes, {} octets utiles par trame",
                proto::capacity(c).2
            );
        }
        crate::say!(
            "  Trames reçues : {} sur {} attendues (perdues : {})",
            t.unique,
            expected,
            expected - t.unique
        );
        crate::say!(
            "  Contenus faux acceptés : {}  (doit rester à 0)",
            t.mismatched
        );
        let mut errs: Vec<_> = self
            .errors
            .iter()
            .map(|(e, n)| format!("{} x{n}", e.label()))
            .collect();
        errs.sort();
        crate::say!(
            "  Trames illisibles vues : {}",
            if errs.is_empty() {
                "aucune".into()
            } else {
                errs.join(", ")
            }
        );
        let fps = t.unique as f64 / secs;
        let avg = t.payload_bytes as f64 / t.unique.max(1) as f64;
        crate::say!(
            "  Durée {:.1} s : {:.1} trames/s, débit utile {:.0} octets/s (charge moyenne {:.0} octets/trame)",
            secs,
            fps,
            t.payload_bytes as f64 / secs,
            avg
        );
        if let Some((_, c)) = t.geometry {
            crate::say!(
                "  Capacité à pleine trame : {:.0} octets/s (objectif ≥ 2000)",
                proto::capacity(c).2 as f64 * fps
            );
        }
        if self.frames_seen > 0 {
            crate::say!(
                "  Captures par trame : {:.1}",
                self.polls as f64 / self.frames_seen as f64
            );
        }
        if self.chats_lost > 0 {
            crate::say!(
                "  Messages de chat incomplets abandonnés : {}",
                self.chats_lost
            );
        }
        if self.cites_lost > 0 {
            crate::say!("  Lignes du miroir citant un message manquant : {}", self.cites_lost);
        }
        if self.band.total_missed > 0 {
            crate::say!("  Trames du bandeau manquées : {} sur {}", self.band.total_missed, self.band.total);
        }
    }
}

/// Message du moteur qui mérite une notification sur le jeu (0.16.6) : montée ou descente du
/// modèle selon la mémoire vidéo, repli après un échec, nouveau modèle prêt (pas le premier de la
/// session, chargé à l'arrivée en jeu).
pub fn model_notice(s: &str, readies: usize) -> Option<(String, String)> {
    let model = |label: &str| label.split(" (étape").next().unwrap_or(label).trim().to_string();
    if let Some(rest) = s.split_once("mémoire vidéo presque pleine").map(|x| x.1) {
        let to = rest.rsplit_once("-> ").map(|x| model(x.1))?;
        return Some(("Traduction : modèle plus léger".into(), format!("Mémoire vidéo presque pleine : passage à {to}.")));
    }
    if let Some(rest) = s.split_once("place revenue dans la mémoire vidéo").map(|x| x.1) {
        let to = rest.rsplit_once("-> ").map(|x| model(x.1))?;
        return Some(("Traduction : meilleur modèle".into(), format!("Place revenue dans la mémoire vidéo : passage à {to}.")));
    }
    if s.contains("trop lent en jeu") || s.contains("; repli sur") {
        let first = model(s.split(" : ").next().unwrap_or(s));
        return Some(("Traduction : repli".into(), format!("{first} écarté : le modèle suivant prend le relais.")));
    }
    if let Some(label) = s.strip_prefix("prêt : ") {
        if readies > 1 {
            return Some(("Traduction prête".into(), format!("{} est actif.", model(label))));
        }
    }
    None
}

/// Confiance de la langue d'une ligne du jeu pour la traduire (0.18.0) : plus exigeante que pour
/// un message de joueur (une ligne du jeu est presque toujours dans la langue du client).
const GAME_LINE_SURE: f32 = 0.5;

/// Sans signe de vie de l'addon pendant ce temps, le miroir est caché.
#[cfg_attr(not(windows), allow(dead_code))]
pub const ALIVE_TIMEOUT: Duration = Duration::from_millis(1200);
/// Bandeau absent de l'image depuis ce temps : jeu recouvert (écran de chargement), 0.17.1.
pub const BANNER_GONE: Duration = Duration::from_millis(300);

/// Traduction d'un seul jeu, la fenêtre de WoW trouvée (outils de développement) ; l'application
/// traduit toutes les fenêtres de WoW ouvertes (`jeux_win::run_games`, 0.15).
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
pub fn run(
    width: usize,
    height: usize,
    poll_ms: u64,
    addons: Option<PathBuf>,
    fonts: FontSource,
    demo: bool,
    opts: mirror::RenderOpts,
    tr: Option<(crate::engine::Config, &'static str, bool)>,
    keep: &mut dyn FnMut() -> bool,
) -> Result<(), String> {
    let client = tr.as_ref().map_or("fr", |t| t.1);
    let spec = crate::jeux_win::GameSpec { hwnd: 0, addons, fonts, client, label: String::new() };
    let engine = tr.map(|(cfg, _, own_too)| (cfg, own_too));
    crate::jeux_win::run_games(width, height, poll_ms, demo, opts, engine, &mut || vec![spec.clone()], keep, true)
}

#[cfg(not(windows))]
pub fn run(
    _width: usize,
    _height: usize,
    _poll_ms: u64,
    _addons: Option<PathBuf>,
    _fonts: FontSource,
    _demo: bool,
    _opts: mirror::RenderOpts,
    _tr: Option<(crate::engine::Config, &'static str, bool)>,
    _keep: &mut dyn FnMut() -> bool,
) -> Result<(), String> {
    Err("le décodeur en direct capture l'écran de Windows : lance-le depuis PowerShell, pas depuis WSL.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_delay_follows_the_active_model() {
        let s = |d: Duration| (d.as_secs_f64() * 100.0).round() / 100.0;
        // Rien de mesuré, rien de retenu : 1 s, marge des premiers messages.
        assert_eq!(s(budget_for(&[], None, 0, 0)), 1.5);
        // Modèle déjà mesuré lors d'une partie précédente : sa durée, avec marge au début.
        assert_eq!(s(budget_for(&[], Some(0.6), 0, 0)), 0.9);
        // Mesures du modèle actif (médiane), plus de marge après ses 3 premières traductions.
        assert_eq!(s(budget_for(&[0.5, 0.7, 0.6, 2.0], Some(1.4), 4, 0)), 0.7);
        // File chargée : allongé ; plafonné.
        assert!(budget_for(&[0.8, 0.8, 0.8], None, 9, crate::engine::PARALLEL * 2) > Duration::from_secs(2));
        assert_eq!(budget_for(&[9.0, 9.0, 9.0], None, 9, 0), mirror::HOLD_MAX);
        // Jamais moins de 0,4 s.
        assert_eq!(s(budget_for(&[0.1, 0.1, 0.1], None, 9, 0)), 0.4);
    }

    #[test]
    fn model_changes_become_game_notices() {
        let n = model_notice("mémoire vidéo presque pleine (0,4 Go libres) : SalamandraTA 7B v3 sur la carte graphique -> TranslateGemma 4B sur la carte graphique (étape 2 sur 5 de la chaîne de repli)", 1).unwrap();
        assert!(n.1.contains("TranslateGemma 4B sur la carte graphique") && !n.1.contains("étape"), "{n:?}");
        assert!(model_notice("place revenue dans la mémoire vidéo (3,1 Go libres) : A -> B (étape 1 sur 5 de la chaîne de repli)", 1).unwrap().1.contains("passage à B"));
        assert!(model_notice("prêt : SalamandraTA 7B v3 sur la carte graphique (étape 1 sur 5 de la chaîne de repli)", 1).is_none(), "premier modèle de la session annoncé");
        // 0.18.0 : bascules selon la charge et la langue, transparentes pour le joueur.
        assert!(model_notice("prêt (bascule automatique) : MiLMMT-46 1B sur la carte graphique (étape 3 sur 4 de la chaîne de repli)", 5).is_none());
        assert!(model_notice("[charge] 12 message(s) en attente (1.5 par seconde) : A (étape 1 sur 4 de la chaîne de repli) -> B (étape 3 sur 4 de la chaîne de repli)", 5).is_none());
        assert!(model_notice("prêt : EuroLLM 1.7B sur la carte graphique (étape 3 sur 5)", 2).unwrap().1.contains("EuroLLM 1.7B"));
        assert!(model_notice("9 phrases déjà traduites en mémoire", 1).is_none());
    }
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    type Log = Rc<RefCell<Vec<(String, &'static str, &'static str, bool)>>>;

    /// Faux traducteur : « <cible> texte », tout de suite.
    struct Fake {
        next: u64,
        log: Log,
        ready: VecDeque<Event>,
    }

    impl Translator for Fake {
        fn submit(&mut self, a: Ask) -> u64 {
            self.next += 1;
            self.log.borrow_mut().push((a.text.clone(), a.src, a.tgt, a.priority == Priority::Send));
            self.ready.push_back(Event::Done { id: self.next, result: Ok(format!("<{}> {}", a.tgt, a.text)), secs: 0.4, cached: false });
            self.next
        }
        fn poll(&mut self) -> Vec<Event> {
            self.ready.drain(..).collect()
        }
    }

    fn live_opt(client: &'static str, own_too: bool) -> (Live, Log) {
        let log: Log = Rc::new(RefCell::new(Vec::new()));
        let mut l = Live::new(None);
        l.enable_mirror(FontSource::None, false, mirror::RenderOpts::default());
        l.enable_translation(Box::new(Fake { next: 0, log: log.clone(), ready: VecDeque::new() }), client, own_too);
        (l, log)
    }

    fn live(client: &'static str) -> (Live, Log) {
        live_opt(client, true)
    }

    fn frag(id: u16, chan: u8, body: &str) -> Vec<u8> {
        let mut p = vec![(id >> 8) as u8, id as u8, 1, 1, chan];
        p.extend_from_slice(body.as_bytes());
        p
    }

    fn chat(l: &mut Live, id: u16, chan: u8, sender: &str, text: &str) {
        l.on_fragment(FRAME_CHAT, &frag(id, chan, &format!("{sender}\u{1F}{text}")), Instant::now());
    }

    #[test]
    fn banner_back_after_a_loading_screen_ends_it() {
        // 0.17.1 : l'écran de chargement recouvre le bandeau. Le chat traduit se cache 0,3 s après
        // sa disparition, et revient dès que le bandeau revient, même si la trame de fin de
        // chargement a été peinte sous l'écran de chargement (mort en instance, libération).
        use crate::decode::{Decoded, Geometry};
        use crate::proto::Frame;
        let (mut l, _log) = live("fr");
        let alive = |seq: u16, ctx: u8| -> Result<Decoded, DecodeError> {
            Ok(Decoded { frame: Frame { ftype: crate::proto::FRAME_ALIVE, seq, payload: vec![1, ctx, 0, 7] }, geometry: Geometry { block: 2, cols: 40, right: 100, bottom: 100 } })
        };
        let t0 = Instant::now();
        l.feed_result(alive(1, 2), t0);
        assert_eq!(l.ctx, 2);
        // Le joueur quitte le monde : trame de chargement lue, puis le bandeau disparaît.
        l.feed_result(alive(2, 2 | crate::engine::CTX_LOADING), t0 + Duration::from_millis(50));
        assert_ne!(l.ctx & crate::engine::CTX_LOADING, 0);
        l.feed_result(Err(DecodeError::NoSync), t0 + Duration::from_millis(100));
        assert!(!l.banner_gone(t0 + Duration::from_millis(300)));
        assert!(l.banner_gone(t0 + Duration::from_millis(401)), "caché 0,3 s après la disparition");
        // Le bandeau revient, encore avec l'ancienne trame : le chargement est fini.
        l.feed_result(alive(2, 2 | crate::engine::CTX_LOADING), t0 + Duration::from_secs(20));
        assert_eq!(l.ctx & crate::engine::CTX_LOADING, 0);
        assert!(!l.banner_gone(t0 + Duration::from_secs(20)));
        // Un instant sans bandeau (moins de 0,3 s) ne lève pas un chargement en cours.
        l.feed_result(alive(3, crate::engine::CTX_LOADING), t0 + Duration::from_secs(21));
        l.feed_result(Err(DecodeError::NoSync), t0 + Duration::from_millis(21_050));
        l.feed_result(alive(3, crate::engine::CTX_LOADING), t0 + Duration::from_millis(21_100));
        assert_ne!(l.ctx & crate::engine::CTX_LOADING, 0);
    }

    #[test]
    fn right_click_on_a_name_takes_that_players_language() {
        // 0.17.0 : clic droit sur le pseudo d'un joueur : sa langue pour l'envoi traduit.
        let (mut l, _log) = live("fr");
        let now = Instant::now();
        assert_eq!(l.lang_of_player("Hans-Ysondre", now), None, "joueur jamais lu");
        chat(&mut l, 1, 14, "Hans-Ysondre", "Guten Abend zusammen, wer kommt mit nach Schwarzfels?");
        assert_eq!(l.lang_of_player("Hans-Ysondre", now), Some("de"));
        assert_eq!(l.take_lang_toast(), None, "annonce seulement pour une demande de l'addon");
        let tr = l.translation().unwrap();
        assert_eq!(tr.target("AUTO", "SAY", "", now), Some("de"));
        // Choix à la main (Trad:ES) : toujours prioritaire.
        assert_eq!(tr.target("ES", "SAY", "", now), Some("es"));
    }

    #[test]
    fn foreign_messages_are_translated_into_the_mirror() {
        // --sans-mes-messages : les messages du joueur restent tels quels.
        let (mut l, log) = live_opt("fr", false);
        let line = "[2. Commerce] [Hans] : Suche Gruppe für die Quest im Schlingendorntal, bin Stufe 38.";
        l.on_fragment(FRAME_MLINE, &frag(7, 0, &format!("FFC0C0\u{1F}{line}")), Instant::now());
        chat(&mut l, 1, 14, "Hans-Ysondre", "Suche Gruppe für die Quest im Schlingendorntal, bin Stufe 38.");
        // Message en français, jargon seul, et message du joueur lui-même : pas traduits.
        chat(&mut l, 2, 14, "Pierre", "Salut tout le monde, quelqu'un pour faire le donjon ?");
        chat(&mut l, 3, 14, "Bob", "LF2M tank heal");
        chat(&mut l, 4, 0x80 | 1, "Moi", "Hello everyone, anyone up for a dungeon run?");
        l.poll_translations();
        assert_eq!(log.borrow().len(), 1);
        assert_eq!(log.borrow()[0].1, "de");
        assert_eq!((log.borrow()[0].2, log.borrow()[0].3), ("fr", false));
        let shown = l.mirror.as_ref().unwrap().shown(7).unwrap();
        assert_eq!(shown, "[2. Commerce] [Hans] : [DE] <fr> Suche Gruppe für die Quest im Schlingendorntal, bin Stufe 38.");
        let st = &l.translation().unwrap().stats;
        assert_eq!((st.received, st.foreign, st.neutral, st.translated), (3, 1, 1, 1));
    }

    #[test]
    fn shift_enter_targets_the_right_language() {
        let (mut l, log) = live("fr");
        // Hans écrit en allemand en chuchotement, Olav en norvégien sur le canal de guilde.
        chat(&mut l, 1, 3, "Hans-Ysondre", "Hallo zusammen, hat jemand Lust auf einen Dungeon?");
        chat(&mut l, 2, 10, "Olav", "takk for gruppen, ha en fin kveld");
        let send = |l: &mut Live, req: u16, dest: &str, chan: &str, target: &str, text: &str| {
            l.on_send_request(req, &format!("s\u{1F}0\u{1F}{dest}\u{1F}{chan}\u{1F}{target}\u{1F}{text}"));
        };
        // Trad:AUTO : chuchotement à Hans -> allemand ; guilde -> norvégien ; dire, inconnu -> anglais.
        send(&mut l, 10, "AUTO", "WHISPER", "Hans", "merci pour le groupe, bonne soirée");
        send(&mut l, 11, "AUTO", "GUILD", "", "merci pour le groupe, bonne soirée");
        send(&mut l, 12, "AUTO", "SAY", "", "merci pour le groupe, bonne soirée");
        // Trad:IT choisi à la main : l'emporte.
        send(&mut l, 13, "IT", "WHISPER", "Hans", "merci pour le groupe, bonne soirée");
        let got: Vec<(&str, &str, bool)> = log.borrow().iter().skip(2).map(|(_, s, t, u)| (*s, *t, *u)).collect();
        assert_eq!(got, [("fr", "de", true), ("fr", "no", true), ("fr", "en", true), ("fr", "it", true)]);
        l.poll_translations();
        assert_eq!(l.translation().unwrap().stats.sent, 4);
        let t0 = Instant::now();
        // Traduction prête, mais boîte de saisie pas encore rouverte : rien à coller.
        assert!(l.sends_due(t0, false).is_empty());
        let ready = |l: &mut Live, id: u16| l.on_state(&[STATE_READY, (id >> 8) as u8, id as u8], Instant::now());
        ready(&mut l, 10);
        // Maj encore tenue : on attend qu'elle soit relâchée (0,6 s au plus).
        assert!(l.sends_due(Instant::now(), true).is_empty());
        assert_eq!(l.sends_due(Instant::now(), false), vec![(10, "<de> merci pour le groupe, bonne soirée".to_string())]);
        // Rendu une seule fois.
        assert!(l.sends_due(Instant::now(), false).is_empty());
        ready(&mut l, 11);
        assert_eq!(l.sends_due(Instant::now() + Duration::from_millis(1600), true).len(), 1, "Maj tenue trop longtemps : collé quand même");
        // Annulé dans le jeu (le joueur reprend la frappe) : jamais collé.
        l.on_state(&[STATE_CANCEL, 0, 12], Instant::now());
        ready(&mut l, 12);
        assert!(l.sends_due(Instant::now(), false).is_empty());
        // Trop tard : abandonné.
        ready(&mut l, 13);
        assert!(l.sends_due(Instant::now() + SEND_DEADLINE + Duration::from_millis(10), false).is_empty());
        assert!(l.sends.get(&13).is_none());
        // Déjà dans la langue visée : le texte d'origine est recollé tel quel, sans traduction.
        send(&mut l, 14, "FR", "SAY", "", "merci pour le groupe");
        ready(&mut l, 14);
        assert_eq!(l.sends_due(Instant::now(), false), vec![(14, "merci pour le groupe".to_string())]);
        assert_eq!(log.borrow().len(), 6);
    }

    #[test]
    fn drafts_make_the_single_press_instant() {
        let (mut l, log) = live("fr");
        let draft = |l: &mut Live, req: u16, text: &str| {
            l.on_send_request(req, &format!("b\u{1F}0\u{1F}DE\u{1F}SAY\u{1F}\u{1F}{text}"));
        };
        // Brouillons traduits pendant la frappe : le dernier sert à l'envoi, sans recalcul.
        draft(&mut l, 20, "merci pour");
        draft(&mut l, 21, "merci pour le groupe");
        l.poll_translations();
        assert_eq!(log.borrow().iter().filter(|e| !e.3).count(), 2, "un brouillon ne passe pas pour un envoi");
        l.on_send_request(22, "s\u{1F}0\u{1F}DE\u{1F}SAY\u{1F}\u{1F}merci pour le groupe");
        assert_eq!(log.borrow().len(), 2, "brouillon déjà traduit : rien à refaire");
        l.on_state(&[STATE_READY, 0, 22], Instant::now());
        let due = l.sends_due(Instant::now(), false);
        assert_eq!(due, vec![(22, "<de> merci pour le groupe".to_string())]);
        // Le message revient dans le chat : affiché avec le texte d'origine du joueur.
        l.on_fragment(FRAME_MLINE, &frag(30, 0, "FFFFFF\u{1F}16:25:53 [Hazè] dit : <de> merci pour le groupe"), Instant::now());
        chat(&mut l, 3, 0x80 | 1, "Hazè-Hyjal", "<de> merci pour le groupe");
        assert_eq!(l.mirror.as_ref().unwrap().shown(30).unwrap(), "16:25:53 [Hazè] dit : [DE] merci pour le groupe");
        assert_eq!(log.borrow().len(), 2, "un envoi traduit qui revient n'est pas retraduit");
        // Envoi pendant que le brouillon du même texte est encore en traduction : il l'attend.
        draft(&mut l, 40, "à demain");
        l.on_send_request(41, "s\u{1F}0\u{1F}DE\u{1F}SAY\u{1F}\u{1F}à demain");
        assert_eq!(log.borrow().len(), 3);
        l.on_state(&[STATE_READY, 0, 41], Instant::now());
        l.poll_translations();
        assert_eq!(l.sends_due(Instant::now(), false), vec![(41, "<de> à demain".to_string())]);
    }

    #[test]
    fn mirror_lines_quote_relayed_messages_by_number() {
        let now = Instant::now();
        let mut b = HashMap::new();
        b.insert(0x2A, ("WTS boost ce soir".to_string(), now));
        assert_eq!(resolve_cites("[4. Services] [Ana]: \u{1D}002A\u{1D} !", &b).as_deref(), Some("[4. Services] [Ana]: WTS boost ce soir !"));
        assert_eq!(resolve_cites("sans citation", &b).as_deref(), Some("sans citation"));
        // Message cité jamais arrivé : la ligne attend son renvoi complet.
        assert_eq!(resolve_cites("x \u{1D}0001\u{1D}", &b), None);
        assert_eq!(resolve_cites("x \u{1D}00", &b), None);
        // Dans le flux : le message relayé, puis la ligne qui le cite.
        let (mut l, _) = live_opt("fr", false);
        l.on_fragment(FRAME_CHAT, &frag(0x2A, 66, "Ana-Hyjal\u{1F}WTS boost ce soir"), now);
        l.on_fragment(FRAME_MLINE, &frag(9, 1, "FFFFFF\u{1F}[2. Commerce] [Ana]: \u{1D}002A\u{1D}"), now);
        assert_eq!(l.mirror.as_ref().unwrap().raw_line(9).as_deref(), Some("[2. Commerce] [Ana]: WTS boost ce soir"));
        l.on_fragment(FRAME_MLINE, &frag(10, 1, "FFFFFF\u{1F}[Bob]: \u{1D}0B0B\u{1D}"), now);
        assert!(l.mirror.as_ref().unwrap().raw_line(10).is_none());
        assert_eq!(l.cites_lost, 1);
    }

    #[test]
    fn foreign_game_lines_are_translated_too() {
        // 0.18.0 : tout ce qui s'affiche dans le chat est dans la langue du client. Message d'un
        // addon en anglais sur un client français : traduit, avec l'acronyme ; une ligne du jeu en
        // français ne l'est pas, et une ligne redécrite n'est pas redemandée.
        let (mut l, log) = live("fr");
        let line = "FFFFFF\u{1F}|cff33ff99DBM|r: Pull in ten seconds, everyone get ready now";
        l.on_fragment(FRAME_MLINE, &frag(50, 0x80, line), Instant::now());
        l.poll_translations();
        assert_eq!(log.borrow().len(), 1);
        assert_eq!(log.borrow()[0].1, "en");
        let shown = l.mirror.as_ref().unwrap().shown(50).unwrap();
        assert!(shown.contains("[EN] <fr> Pull in ten seconds"), "{shown}");
        l.on_fragment(FRAME_MLINE, &frag(51, 0x80, "FFFFFF\u{1F}Vous recevez le butin : quelques pièces d'argent"), Instant::now());
        l.on_fragment(FRAME_MLINE, &frag(52, 0x80, line), Instant::now());
        l.poll_translations();
        assert_eq!(log.borrow().len(), 1, "{:?}", log.borrow());
    }

    #[test]
    fn own_messages_and_auto_follow_the_channel() {
        let (mut l, log) = live("fr");
        // Le joueur écrit lui-même en anglais : traduit vers le français, avec l'acronyme.
        l.on_fragment(FRAME_MLINE, &frag(5, 0, "FFFFFF\u{1F}[Hazè] dit : Hello everyone, anyone up for a dungeon run?"), Instant::now());
        chat(&mut l, 1, 0x80 | 1, "Hazè-Hyjal", "Hello everyone, anyone up for a dungeon run?");
        l.poll_translations();
        assert_eq!(log.borrow()[0].1, "en");
        assert_eq!(l.mirror.as_ref().unwrap().shown(5).unwrap(), "[Hazè] dit : [EN] <fr> Hello everyone, anyone up for a dungeon run?");
        // « salut » : français pour un client français, jamais traduit.
        chat(&mut l, 2, 0x80 | 1, "Hazè-Hyjal", "salut");
        assert_eq!(log.borrow().len(), 1);
        // Canal surtout français : Trad:AUTO n'y traduit pas ; une phrase anglaise du joueur compte.
        let now = Instant::now();
        for (i, m) in ["bonjour à tous", "quelqu'un pour le donjon ?", "on part dans 5 minutes"].iter().enumerate() {
            chat(&mut l, 10 + i as u16, 14, &format!("Joueur{i}"), m);
        }
        let tr = l.translation().unwrap();
        assert_eq!(tr.target("AUTO", "CHANNEL", "", now), Some("fr"));
        // Sans rien vu sur un canal : l'anglais.
        assert_eq!(tr.target("AUTO", "PARTY", "", now), Some("en"));
        // Chaque canal numéroté a sa langue (addon 0.12 : 64 + numéro) : 1. Général en français,
        // 3. Commerce en anglais.
        chat(&mut l, 20, 64 + 1, "Pierre", "quelqu'un pour aider avec la quête du marais ?");
        for (i, m) in ["Hello need craft, anyone around?", "selling flasks, whisper me for the price"].iter().enumerate() {
            chat(&mut l, 21 + i as u16, 64 + 3, &format!("Trader{i}"), m);
        }
        let tr = l.translation().unwrap();
        assert_eq!(tr.target("AUTO", "CHANNEL", "3", now), Some("en"));
        assert_eq!(tr.target("AUTO", "CHANNEL", "1", now), Some("fr"));
    }

    #[test]
    fn auto_answers_the_foreign_speaker_even_if_others_talked_since() {
        // 0.17.1 : Hans parle allemand en guilde, deux Français répondent, le joueur répond à
        // Hans en Trad:AUTO : en allemand.
        let (mut l, _log) = live("fr");
        chat(&mut l, 1, 10, "Hans-Ysondre", "Hat jemand Lust, heute Abend die Schwarzfelsspitze zu machen?");
        chat(&mut l, 2, 10, "Pierre", "moi je peux après manger");
        chat(&mut l, 3, 10, "Paul", "pareil, vers 21 h");
        let now = Instant::now();
        let tr = l.translation().unwrap();
        assert_eq!(tr.target("AUTO", "GUILD", "", now), Some("de"));
        // 5 minutes plus tard, plus d'interlocuteur étranger : la langue du canal (le français,
        // rien à traduire).
        assert_eq!(tr.target("AUTO", "GUILD", "", now + Duration::from_secs(301)), Some("fr"));
    }
}
