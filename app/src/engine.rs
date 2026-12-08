#![cfg_attr(not(windows), allow(dead_code))]
//! Traduction en usage réel : le serveur llama.cpp tourne sur la première étape de la chaîne de
//! repli (estimation, `plan.rs`) dont le modèle est installé, et passe à l'étape suivante si
//! celle-ci échoue en jeu — sans test chez le joueur :
//!   - plantage du serveur ou manque de mémoire : noté (essais.tsv), étape suivante permise ;
//!   - trop lent (latence médiane des 10 derniers messages au-delà du seuil) : noté, prochaine
//!     étape plus rapide.
//!
//! Pour que la traduction paraisse instantanée :
//!   - jusqu'à 4 messages sont traduits à la fois : le serveur les calcule ensemble, en relisant
//!     le modèle une seule fois par jeton pour tous (la charge sur la carte, qui suit ces relectures,
//!     est celle d'un seul message). Les messages reçus partent par vagues : au plus une vague toutes
//!     les 60 / capacité secondes, pour que la baisse d'images par seconde reste sous 5 % ;
//!   - un message reçu qui ne serait pas prêt avant que sa ligne doive s'afficher (4 s) n'est pas
//!     traduit : il s'affiche tel quel ;
//!   - les demandes du joueur (Maj+Entrée, puis brouillons en cours de frappe) passent devant ;
//!   - les phrases déjà traduites sont gardées sur le disque (`phrases.tsv`) et resservent, sans
//!     calcul, d'une partie à l'autre (annonces du commerce, formules de politesse). Les liens
//!     d'objets y sont des repères : « WTS [1] pst » sert quel que soit l'objet.
//!
//! Liens, icônes, noms du jeu et jargon sont protégés (`glossary.rs`).

use std::collections::{HashMap, VecDeque};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::bench::{self, Case, Format};
use crate::burst::{self, Bursts};
use crate::catalog::{self, Place, Trial, Verdict};
use crate::glossary::{self, Protected};
use crate::plan::{self, Candidate, Failure, Plan};

/// Ordre de passage : l'envoi du joueur, puis son brouillon, puis les messages reçus.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Priority {
    Send,
    Draft,
    Received,
}

/// Une traduction demandée.
#[derive(Clone, Debug)]
pub struct Ask {
    pub text: String,
    pub src: &'static str,
    pub tgt: &'static str,
    pub priority: Priority,
    /// Brouillons d'une même saisie : un brouillon plus récent remplace les anciens en attente.
    pub group: Option<u64>,
    /// Jeu qui la demande (0.15.1, plusieurs fenêtres de WoW ; 0 : un seul jeu). À priorité
    /// égale, les demandes de la fenêtre de WoW active passent devant (`set_focus`).
    pub game: usize,
}

/// Une traduction à faire.
#[derive(Clone, Debug)]
pub struct Job {
    pub id: u64,
    pub ask: Ask,
    pub queued: Instant,
}

#[derive(Debug)]
pub enum Event {
    Done { id: u64, result: Result<String, String>, secs: f64, cached: bool },
    /// Message reçu qui ne sera pas prêt à temps (0.18.0) : sa ligne s'affiche telle quelle tout
    /// de suite, mais il reste à traduire ; la traduction remplacera la ligne à son arrivée.
    Deferred { id: u64 },
    /// Modèle actif, repli, erreur de lancement : à afficher.
    Status(String),
    /// Modèle supérieur à proposer au joueur (mesures en jeu, 0.14).
    Propose(crate::conseil::Proposal),
}

/// Ce que la boucle du jeu attend d'un traducteur (le vrai, ou un faux pour les tests).
pub trait Translator {
    fn submit(&mut self, ask: Ask) -> u64;
    fn poll(&mut self) -> Vec<Event>;
}

pub struct Config {
    /// Dossier de la version de WoW (réglages graphiques pour l'estimation).
    pub wow: Option<PathBuf>,
    pub models: PathBuf,
    pub port: u16,
    pub log: PathBuf,
    /// Mémoire des phrases (None : en mémoire seulement).
    pub phrases: Option<PathBuf>,
}

pub struct Engine {
    tx: Sender<Job>,
    rx: Receiver<Event>,
    next: u64,
}

impl Engine {
    pub fn start(cfg: Config) -> Engine {
        let (jtx, jrx) = mpsc::channel();
        let (etx, erx) = mpsc::channel();
        std::thread::spawn(move || worker(cfg, jrx, etx));
        Engine { tx: jtx, rx: erx, next: 1 }
    }
}

impl Translator for Engine {
    fn submit(&mut self, ask: Ask) -> u64 {
        let id = self.next;
        self.next += 1;
        let _ = self.tx.send(Job { id, ask, queued: Instant::now() });
        id
    }
    fn poll(&mut self) -> Vec<Event> {
        self.rx.try_iter().collect()
    }
}

// --- Contexte du joueur (addon 0.13.3) ---------------------------------------------------------

/// Contexte de chaque jeu ouvert (0.15 : plusieurs à la fois), par numéro de jeu.
static CONTEXTS: std::sync::Mutex<Vec<(usize, u8, u8)>> = std::sync::Mutex::new(Vec::new());
pub const CTX_COMBAT: u8 = 1;
pub const CTX_INSTANCE: u8 = 2;
pub const CTX_RAID: u8 = 4;
pub const CTX_AFK: u8 = 8;
pub const CTX_LOCKED: u8 = 16;
/// Écran de chargement (addon 0.17.0) : rien n'est dessiné sur le jeu jusqu'à sa fin.
pub const CTX_LOADING: u8 = 32;

/// Contexte reçu de l'addon : combat, instance, raid, absence, chat verrouillé. Reçu une fois :
/// le joueur est en jeu (le premier modèle est choisi d'après la mémoire vidéo d'alors).
pub fn set_context(c: u8) {
    set_context_of(0, c);
}

/// Contexte d'un des jeux ouverts (0.15) : le moteur voit l'union de tous (un jeu en combat
/// suffit à retenir les bascules de modèle).
pub fn set_context_of(game: usize, c: u8) {
    if let Ok(mut v) = CONTEXTS.lock() {
        match v.iter_mut().find(|e| e.0 == game) {
            Some(e) => e.1 = c,
            None => v.push((game, c, 0)),
        }
    }
    IN_WORLD.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Fenêtre de WoW active (0.15.1) : ses demandes passent devant celles des autres jeux, à
/// priorité égale (envoi, brouillon, message reçu). 0 : aucune (WoW pas au premier plan).
static FOCUS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn set_focus(game: usize) {
    FOCUS.store(game, std::sync::atomic::Ordering::Relaxed);
}

fn focus() -> usize {
    FOCUS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Rang d'une demande dans la file : priorité, puis fenêtre active d'abord, puis ancienneté.
fn rank(j: &Job, focus: usize) -> (Priority, bool, i128) {
    // 0.18.0 : messages reçus du plus récent au plus ancien (ce qui vient de s'afficher d'abord ;
    // les plus anciens, différés au besoin, sont repris ensuite) ; demandes du joueur dans l'ordre.
    let t = j.queued.saturating_duration_since(*EPOCH).as_nanos() as i128;
    let age_key = if j.ask.priority == Priority::Received { -t } else { t };
    (j.ask.priority, focus != 0 && j.ask.game != focus, age_key)
}

/// Origine des clés d'ordre de la file.
static EPOCH: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(|| Instant::now() - Duration::from_secs(86_400));

/// Jeu fermé : son contexte ne compte plus.
pub fn forget_game(game: usize) {
    if let Ok(mut v) = CONTEXTS.lock() {
        v.retain(|e| e.0 != game);
    }
}

static IN_WORLD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Réglages graphiques de WoW (addon 0.14.2) : numéro changé par l'addon à chaque réglage
/// graphique modifié dans le jeu (0 : connexion ou /reload).
pub fn set_gfx(g: u8) {
    set_gfx_of(0, g);
}

/// Réglages graphiques d'un des jeux ouverts : le numéro vu par le moteur change dès que l'un
/// d'eux change.
pub fn set_gfx_of(game: usize, g: u8) {
    if let Ok(mut v) = CONTEXTS.lock() {
        match v.iter_mut().find(|e| e.0 == game) {
            Some(e) => e.2 = g,
            None => v.push((game, 0, g)),
        }
    }
}

fn gfx() -> u8 {
    CONTEXTS.lock().map(|v| v.iter().fold(0u8, |a, e| a.wrapping_add(e.2))).unwrap_or(0)
}

pub fn context() -> u8 {
    CONTEXTS.lock().map(|v| v.iter().fold(0u8, |a, e| a | e.1)).unwrap_or(0)
}

// --- Commandes (0.14) : téléchargements finis, propositions acceptées ou écartées --------------

/// Commande pour le moteur, traitée hors combat (sauf `Refuse`).
#[derive(Clone, Debug, PartialEq)]
pub enum Control {
    /// Modèles installés ou mesures changés : chaîne recalculée, le meilleur modèle installé pris.
    Replan,
    /// Proposition acceptée (`/chevaliers monter`).
    Accept,
    /// Proposition écartée (`/chevaliers non`).
    Refuse,
    /// Modèle choisi par le joueur, maintenant installé : essayé.
    Prefer(&'static str, Place),
}

static MAILBOX: std::sync::Mutex<Vec<Control>> = std::sync::Mutex::new(Vec::new());

pub fn post(c: Control) {
    if let Ok(mut m) = MAILBOX.lock() {
        if !m.contains(&c) {
            m.push(c);
        }
    }
}

/// Commandes à traiter maintenant : toutes hors combat, seulement les refus en combat.
fn take_controls(combat: bool) -> Vec<Control> {
    let Ok(mut m) = MAILBOX.lock() else { return Vec::new() };
    if !combat {
        return std::mem::take(&mut *m);
    }
    let (now, later): (Vec<Control>, Vec<Control>) = m.drain(..).partition(|c| *c == Control::Refuse);
    *m = later;
    now
}

/// En combat (ou chat verrouillé) : ni bascule de modèle, ni panneau sur l'écran.
pub fn in_combat() -> bool {
    context() & (CTX_COMBAT | CTX_LOCKED) != 0
}

/// Relevé de la mémoire vidéo pendant le jeu (module `gouverneur`) ; plus souvent près de la
/// saturation.
const VRAM_CHECK: Duration = Duration::from_secs(5);
const VRAM_CHECK_NEAR: Duration = Duration::from_secs(2);

/// Traductions menées en même temps (emplacements du serveur, `llama::SLOTS`).
pub const PARALLEL: usize = crate::llama::SLOTS as usize;
/// Temps laissé à un message reçu pour être traduit (0.12.4 : 60 s ; avant, 4 s). Sa ligne
/// s'affiche telle quelle au bout de `mirror::HOLD_MAX` au plus, et la traduction la remplace à
/// son arrivée : tout message dans une autre langue que celle du client est traduit.
pub const RECEIVED_DEADLINE: Duration = Duration::from_secs(60);
/// Messages différés (0.18.0) : traduits quand la file des messages reçus est vide, les plus
/// récents d'abord ; au-delà de ce temps (lignes sorties du chat), abandonnés.
pub const DEFERRED_MAX: Duration = Duration::from_secs(300);
pub const DEFERRED_CAP: usize = 200;

// --- Mémoire des phrases --------------------------------------------------------------------------

type Key = (String, String, String);

/// Phrases déjà traduites, par (origine, cible, phrase avec ses repères). Chaque traduction garde
/// la qualité du modèle qui l'a faite : un modèle meilleur ne réutilise pas celle d'un moins bon.
pub struct Memory {
    map: HashMap<Key, (String, u8)>,
    order: VecDeque<Key>,
    cap: usize,
    file: Option<PathBuf>,
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\t', "\\t").replace('\n', "\\n")
}

fn unesc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some(o) => out.push(o),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

impl Memory {
    pub fn new(cap: usize) -> Memory {
        Memory { map: HashMap::new(), order: VecDeque::new(), cap, file: None }
    }

    /// Relit le fichier (les plus récentes l'emportent) ; s'il a beaucoup grossi, il est réécrit.
    pub fn load(path: &Path, cap: usize) -> Memory {
        let mut m = Memory::new(cap);
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let mut lines = 0;
        for l in text.lines() {
            let f: Vec<&str> = l.splitn(5, '\t').collect();
            if f.len() == 5 {
                lines += 1;
                m.insert(f[0], f[1], &unesc(f[3]), unesc(f[4]), f[2].parse().unwrap_or(1));
            }
        }
        if lines > cap * 2 {
            let mut out = String::new();
            for k in &m.order {
                let (t, q) = &m.map[k];
                out.push_str(&format!("{}\t{}\t{q}\t{}\t{}\n", k.0, k.1, esc(&k.2), esc(t)));
            }
            let _ = std::fs::write(path, out);
        }
        m.file = Some(path.to_path_buf());
        m
    }

    fn key(piece: &str, src: &str, tgt: &str) -> Key {
        (src.to_string(), tgt.to_string(), piece.split_whitespace().collect::<Vec<_>>().join(" "))
    }

    fn insert(&mut self, src: &str, tgt: &str, piece: &str, out: String, quality: u8) {
        let k = Self::key(piece, src, tgt);
        if self.map.insert(k.clone(), (out, quality)).is_none() {
            self.order.push_back(k);
            while self.order.len() > self.cap {
                if let Some(old) = self.order.pop_front() {
                    self.map.remove(&old);
                }
            }
        }
    }

    /// Traduction gardée, faite par un modèle au moins aussi bon que `quality`.
    pub fn get(&self, piece: &str, src: &str, tgt: &str, quality: u8) -> Option<&str> {
        self.map.get(&Self::key(piece, src, tgt)).filter(|(_, q)| *q >= quality).map(|(t, _)| t.as_str())
    }

    pub fn put(&mut self, piece: &str, src: &str, tgt: &str, out: &str, quality: u8) {
        self.insert(src, tgt, piece, out.to_string(), quality);
        if let Some(f) = &self.file {
            if let Ok(mut fh) = std::fs::OpenOptions::new().create(true).append(true).open(f) {
                let k = Self::key(piece, src, tgt);
                let _ = writeln!(fh, "{src}\t{tgt}\t{quality}\t{}\t{}", esc(&k.2), esc(out));
            }
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }
}

/// Phrases d'un message (une traduction et une entrée de mémoire chacune) : coupé aux fins de
/// phrase, et les morceaux trop longs aux virgules.
pub fn sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = text.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        cur.push(*c);
        let end = matches!(c, '.' | '!' | '?' | '…') && chars.get(i + 1).is_none_or(|n| n.is_whitespace());
        if end && cur.chars().filter(|c| c.is_alphabetic()).count() >= 2 {
            out.push(cur.trim().to_string());
            cur.clear();
        }
    }
    if !cur.trim().is_empty() {
        match out.last_mut() {
            // Reste sans lettres (« :) ») : avec la phrase d'avant.
            Some(last) if !cur.chars().any(char::is_alphabetic) => {
                last.push(' ');
                last.push_str(cur.trim());
            }
            _ => out.push(cur.trim().to_string()),
        }
    }
    out.into_iter().flat_map(|s| burst::split_sentences(&s, 160)).collect()
}

// --- File d'attente --------------------------------------------------------------------------------

/// Prochaines demandes à lancer, dans l'ordre : celles du joueur dès qu'un emplacement est libre ;
/// les messages reçus par vague (tous les emplacements libres d'un coup), une vague au plus toutes
/// les `gap` secondes.
pub fn pick(queue: &VecDeque<Job>, free: usize, wave_ok: bool) -> Vec<usize> {
    pick_for(queue, free, wave_ok, focus())
}

/// Comme `pick`, la fenêtre active donnée.
///
/// Plusieurs WoW (0.17.7) : les messages reçus d'une fenêtre de fond attendent tant que la
/// fenêtre active en a à traduire, et passent un seul par vague : le modèle reste disponible pour
/// la fenêtre active (moins de charge, pas de repli pour lenteur). Ceux qui attendent trop
/// s'affichent tels quels. Les envois du joueur ne sont jamais retenus.
pub fn pick_for(queue: &VecDeque<Job>, free: usize, wave_ok: bool, focus: usize) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..queue.len()).collect();
    idx.sort_by_key(|&i| rank(&queue[i], focus));
    let background = |j: &Job| focus != 0 && j.ask.game != focus && j.ask.priority == Priority::Received;
    let front_waiting = queue.iter().any(|j| j.ask.priority == Priority::Received && !background(j));
    let mut out = Vec::new();
    let mut bg = 0;
    for i in idx {
        if out.len() >= free {
            break;
        }
        if queue[i].ask.priority == Priority::Received && !wave_ok {
            continue;
        }
        if background(&queue[i]) {
            if front_waiting || bg >= 1 {
                continue;
            }
            bg += 1;
        }
        out.push(i);
    }
    out
}


/// Messages reçus qui ne seraient plus prêts à temps (leur ligne s'affiche telle quelle).
#[cfg(test)]
pub fn too_late(job: &Job, now: Instant, expected: Duration) -> bool {
    job.ask.priority == Priority::Received && now + expected > job.queued + RECEIVED_DEADLINE
}

/// Messages reçus qui ne seraient pas prêts à temps, compte tenu de ceux qui passent avant eux
/// (vagues de `PARALLEL` au plus, une toutes les `max(expected, gap)`) : rendus tout de suite
/// (leur ligne s'affiche telle quelle) plutôt qu'au bout de l'attente (0.12.3, chat très actif).
/// `wave_busy` : une vague de messages reçus est en cours.
pub fn overdue(
    queue: &VecDeque<Job>,
    now: Instant,
    expected: Duration,
    next_wave: Instant,
    wave_busy: bool,
    gap: Duration,
) -> Vec<usize> {
    let period = expected.max(gap);
    let mut base = now.max(next_wave);
    if wave_busy {
        base = base.max(now + expected / 2);
    }
    let mut order: Vec<usize> = (0..queue.len()).filter(|&i| queue[i].ask.priority == Priority::Received).collect();
    let f = focus();
    order.sort_by_key(|&i| rank(&queue[i], f));
    let mut ahead = 0usize;
    let mut out = Vec::new();
    for i in order {
        let finish = base + period * (ahead / PARALLEL) as u32 + expected;
        if finish > queue[i].queued + RECEIVED_DEADLINE {
            out.push(i);
        } else {
            ahead += 1;
        }
    }
    out.sort_unstable();
    out
}

// --- Traduction ------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Server {
    port: u16,
    format: Format,
    bursts: Option<Bursts>,
}

struct Running {
    child: Child,
    srv: Server,
    pos: usize,
    gap: f64,
    quality: u8,
    /// Modèle et place (« X sur la carte graphique ») : retrouvé dans une chaîne recalculée.
    label: Option<String>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn translate_piece(s: Server, piece: &str, src: &str, tgt: &str) -> Result<String, String> {
    let case = Case { src: src.to_string(), tgt: tgt.to_string(), text: piece.to_string() };
    let (path, body) = bench::request(s.format, &case);
    let out = match s.bursts {
        Some(b) => {
            let (prompt, params) = burst::raw_prompt(s.port, path, &body)?;
            let t = burst::generate(s.port, &prompt, &params, 200, &|| b, None, &mut |_, _| {})?.text;
            bench::parse_reply(&serde_json::json!({ "content": t })).0
        }
        None => {
            let (code, b) = bench::http(s.port, "POST", path, Some(&body), Duration::from_secs(60))?;
            if code != 200 {
                return Err(format!("HTTP {code}"));
            }
            let v: Value = serde_json::from_str(&b).map_err(|e| format!("réponse illisible : {e}"))?;
            bench::parse_reply(&v).0
        }
    };
    Ok(bench::clean(&case, out.trim()).replace('\n', " "))
}

/// Message en cours : phrases, et leurs traductions (gardées ou à faire).
struct Work {
    job: Job,
    prot: Protected,
    pieces: Vec<String>,
    outs: Vec<Option<String>>,
    started: Instant,
    /// Traduit par le modèle de secours (0.18.0).
    relief: bool,
}

impl Work {
    fn new(job: Job, mem: &Memory, quality: u8) -> Work {
        let prot = glossary::protect(&job.ask.text, job.ask.src, job.ask.tgt);
        let pieces = if prot.text.chars().filter(|c| c.is_alphabetic()).count() < 2 { Vec::new() } else { sentences(&prot.text) };
        let outs = pieces.iter().map(|p| mem.get(p, job.ask.src, job.ask.tgt, quality).map(String::from)).collect();
        Work { job, prot, pieces, outs, started: Instant::now(), relief: false }
    }

    fn missing(&self) -> Vec<String> {
        self.pieces.iter().zip(&self.outs).filter(|(_, o)| o.is_none()).map(|(p, _)| p.clone()).collect()
    }

    /// Texte final, une fois toutes les phrases traduites.
    fn text(&self) -> String {
        if self.pieces.is_empty() {
            return glossary::restore(&self.prot.text, &self.prot);
        }
        let joined: Vec<&str> = self.outs.iter().map(|o| o.as_deref().unwrap_or("")).collect();
        glossary::restore(&joined.join(" "), &self.prot)
    }
}

// --- Serveur ---------------------------------------------------------------------------------------

fn server_exe(place: Place) -> Option<PathBuf> {
    let exe = if cfg!(windows) { "llama-server.exe" } else { "llama-server" };
    let dir = catalog::runtime_dir();
    // Le moteur Vulkan sert aussi sur le processeur (--device none) ; à défaut, le moteur processeur.
    let order: &[&str] = if place == Place::Gpu { &["vulkan"] } else { &["vulkan", "cpu"] };
    order.iter().find_map(|r| catalog::runtime_build(&dir, r).map(|d| d.join(exe)).filter(|p| p.is_file()))
}

/// Lancement préparé (0.18.0) : ce qu'il faut pour charger un modèle, à part du plan, pour que le
/// chargement se fasse dans un fil à côté (la traduction continue avec le modèle de secours).
struct LaunchSpec {
    exe: PathBuf,
    model: PathBuf,
    cand: Candidate,
    threads: usize,
    tuning: crate::llama::Tuning,
    pos: usize,
    port: u16,
    log: PathBuf,
    refused: PathBuf,
    exe_key: String,
}

fn prepare(cfg: &Config, plan: &Plan, pos: usize, port: u16, log: PathBuf, allow_draft: bool) -> Result<LaunchSpec, (Failure, String)> {
    let c = plan.step(pos).ok_or((Failure::Crash, "étape inconnue".to_string()))?;
    let model = cfg.models.join(c.model.file);
    let exe = server_exe(c.place).ok_or((Failure::Crash, "moteur llama.cpp absent (installation --telecharger)".to_string()))?;
    let mut tuning = crate::llama::Tuning::gentle();
    // Cache 8 bits déjà refusé par ce moteur (0.15) : plus essayé.
    let refused = catalog::runtime_dir().join("cache-8bits-refuse.txt");
    let exe_key = exe.to_string_lossy().to_lowercase();
    if std::fs::read_to_string(&refused).is_ok_and(|t| t.lines().any(|l| l.trim() == exe_key)) {
        tuning.kv_cache_8bit = false;
    }
    // Brouillon (0.17.8) : le pack Europe sur la carte, avec le pack low comme brouillon, quand un
    // test en jeu sur ce PC a montré qu'il traduit ainsi plus vite sans plus de baisse d'images
    // par seconde (/chevaliers essai 4b-brouillon). Même traduction, mot pour mot.
    if allow_draft
        && c.place == Place::Gpu
        && c.model.id == catalog::ON_DEMAND[0].id
        && catalog::installed_in(&cfg.models, &catalog::LOW_PACK)
        && catalog::draft_better(&catalog::read_trials(), c.model.file)
    {
        tuning.draft = Some(cfg.models.join(catalog::LOW_PACK.file));
        crate::say!("[traduction] {} avec le brouillon {} (plus rapide au test en jeu sur ce PC)", c.model.name, catalog::LOW_PACK.name);
    }
    Ok(LaunchSpec { exe, model, cand: c.clone(), threads: plan.threads, tuning, pos, port, log, refused, exe_key })
}

/// Chargement (dans un fil à part depuis la 0.18.0).
fn run_launch(mut sp: LaunchSpec) -> Result<Running, (Failure, String)> {
    let first = start_server(&sp);
    // Pas la place pour le brouillon : le modèle seul, ce n'est pas un échec du modèle.
    let first = match first {
        Err((Failure::Memory, why)) if sp.tuning.draft.is_some() => {
            crate::say!("[traduction] brouillon sans la place ({why}) : {} seul", sp.cand.model.name);
            sp.tuning.draft = None;
            start_server(&sp)
        }
        r => r,
    };
    match first {
        // Moteur qui refuse le cache 8 bits (attention « flash » indisponible) : relancé sans, et
        // retenu pour les prochaines fois. Ce n'est pas un échec du modèle.
        Err((Failure::Memory, why)) if sp.tuning.kv_cache_8bit && crate::llama::kv_refused(&std::fs::read_to_string(&sp.log).unwrap_or_default()) => {
            crate::say!("[traduction] cache 8 bits refusé par ce moteur ({why}) : relance avec le cache ordinaire");
            let mut list = std::fs::read_to_string(&sp.refused).unwrap_or_default();
            list.push_str(&sp.exe_key);
            list.push('\n');
            let _ = std::fs::write(&sp.refused, list);
            sp.tuning.kv_cache_8bit = false;
            start_server(&sp)
        }
        r => r,
    }
}

/// Chargement lancé dans un fil ; le résultat arrive par le canal.
fn spawn_launch(sp: LaunchSpec) -> Receiver<Result<Running, (Failure, String)>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(run_launch(sp));
    });
    rx
}

fn start_server(sp: &LaunchSpec) -> Result<Running, (Failure, String)> {
    let c = &sp.cand;
    let log = std::fs::File::create(&sp.log).map_err(|e| (Failure::Crash, format!("{} : {e}", sp.log.display())))?;
    let l = crate::llama::Launch { exe: &sp.exe, model: &sp.model, port: sp.port, place: c.place, threads: sp.threads, tuning: &sp.tuning };
    let child = crate::llama::spawn(&l, log).map_err(|e| (Failure::Crash, e))?;
    let mut r = Running {
        child,
        srv: Server { port: sp.port, format: Format::guess(&sp.model), bursts: (c.place == Place::Gpu).then(Bursts::gentle) },
        pos: sp.pos,
        gap: c.min_gap(),
        quality: c.model.quality,
        label: Some(c.label()),
    };
    let t0 = Instant::now();
    loop {
        if let Ok(Some(st)) = r.child.try_wait() {
            // Arrêt pendant le chargement : presque toujours la mémoire.
            return Err((Failure::Memory, format!("le serveur s'est arrêté pendant le chargement ({st})")));
        }
        if let Ok((200, _)) = bench::http(sp.port, "GET", "/health", None, Duration::from_secs(2)) {
            break;
        }
        if t0.elapsed() > Duration::from_secs(300) {
            return Err((Failure::Crash, "modèle toujours pas chargé après 5 min".into()));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    if c.place == Place::Gpu {
        let _ = crate::llama::apply_priority(r.child.id(), c.place, &sp.tuning);
        // Carte saturée une fois le modèle chargé (0.14.2 : seuil de saturation, plus de réserve).
        if let Some((_, free)) = bench::vram_now() {
            if free < bench::saturation_now() {
                return Err((Failure::Memory, format!("plus que {} de mémoire vidéo libre une fois le modèle chargé", crate::hw::gib(free))));
            }
        }
    }
    Ok(r)
}

/// Note l'échec pour ce PC : la chaîne du prochain lancement en tient compte.
fn note(c: &Candidate, f: Failure, detail: &str) {
    let mut screen = bench::wow_screen().map_or(String::new(), |(w, h)| format!(";ecran={w}x{h}"));
    // Version du jeu (0.12.6) : un échec sur retail ne vaut pas pour Forever.
    if let Some(v) = bench::wow_flavor() {
        screen += &format!(";version={v}");
    }
    let verdict = match f {
        Failure::Crash => Verdict::Crash,
        Failure::Memory => Verdict::Memory,
        Failure::Heavy | Failure::Slow => Verdict::Heavy,
    };
    catalog::record_trial(
        c.model.file,
        c.place,
        &Trial { verdict, when: catalog::now_secs(), drop: None, detail: format!("en jeu : {detail}{screen}") },
    );
}

fn median(v: &VecDeque<f64>) -> f64 {
    let mut s: Vec<f64> = v.iter().copied().collect();
    s.sort_by(f64::total_cmp);
    s.get(s.len() / 2).copied().unwrap_or(0.0)
}

fn step_label(plan: &Plan, pos: usize) -> String {
    let c = plan.step(pos).unwrap();
    let gap = c.min_gap();
    format!(
        "{} (étape {} sur {} de la chaîne de repli{})",
        c.label(),
        pos + 1,
        plan.chain.len(),
        if gap > 3.0 { format!(", messages reçus par vagues de {PARALLEL} au plus toutes les {gap:.1} s").replace('.', ",") } else { String::new() }
    )
}

/// Le modèle choisi par le joueur pour ces conditions a échoué : choix oublié, la chaîne de la
/// règle reprend (la proposition reviendra, avec l'échec dans son avertissement).
fn drop_choice(key: &str, c: &Candidate) {
    if crate::conseil::choice(key).is_some_and(|(m, p)| m.id == c.model.id && p == c.place) {
        crate::conseil::set_choice(key, None);
    }
}

/// Chaîne de ce PC, avec le modèle choisi par le joueur en tête.
fn plan_with_choice(cfg: &Config, key: Option<&str>) -> (Plan, String) {
    let hw = crate::hw::detect();
    let mut plan = plan::for_this_pc(&hw, cfg.wow.as_deref());
    let k = key.map(String::from).unwrap_or_else(|| crate::mesures::key(plan.conditions.flavor.as_deref(), plan.conditions.size));
    crate::conseil::apply_choice(&mut plan, crate::conseil::choice(&k));
    (plan, k)
}

/// La chaîne vue par le gouverneur de la mémoire vidéo.
fn gov_steps(plan: &Plan, installed: &dyn Fn(&Candidate) -> bool) -> Vec<crate::gouverneur::Step> {
    (0..plan.chain.len())
        .filter_map(|p| plan.step(p))
        .map(|c| crate::gouverneur::Step { label: c.label(), gpu: c.place == Place::Gpu, footprint: c.footprint, usable: installed(c) })
        .collect()
}

/// Place pour le modèle à la première installation (aucune mesure dans ces conditions) : la carte,
/// moins les autres programmes, moins WoW compté 7 Go (règle de référence).
pub fn first_install_room(dedicated: u64, others: u64) -> u64 {
    dedicated.saturating_sub(others).saturating_sub(catalog::WOW_VRAM_REFERENCE)
}

/// Détour (0.17.6) : le modèle actif ne sait pas traduire une langue reçue (EuroLLM 1.7B : 6
/// langues) ; un modèle qui la traduit est chargé le temps qu'il en faut, puis le modèle d'avant
/// revient après `DETOUR_STAY` sans message dans une telle langue.
struct Detour {
    home: Option<usize>,
    target: usize,
    last_need: Instant,
}

const DETOUR_STAY: Duration = Duration::from_secs(60);
/// Modèle de détour qui n'a pas pu se charger : pas réessayé avant ce délai.
const DETOUR_BAN: Duration = Duration::from_secs(600);

/// Étape de la chaîne pour traduire `src` -> `tgt` à la place de l'étape `cur` : la première
/// (dans l'ordre de la chaîne) installée, qui traduit cette paire, et qui tient dans la mémoire
/// vidéo libre (celle du modèle actif comprise, il est déchargé) si elle va sur la carte.
pub fn detour_target(
    plan: &Plan,
    cur: usize,
    src: &str,
    tgt: &str,
    installed: &dyn Fn(&Candidate) -> bool,
    free: Option<u64>,
    banned: &dyn Fn(&str) -> bool,
) -> Option<usize> {
    (0..plan.chain.len()).find(|&p| {
        p != cur
            && plan.step(p).is_some_and(|c| {
                c.model.langs.covers(src, tgt)
                    && installed(c)
                    && !banned(&c.label())
                    && (c.place != Place::Gpu || free.is_none_or(|f| c.footprint <= f))
            })
    })
}

/// Mémoire vidéo libre en comptant celle du modèle chargé (s'il est sur la carte).
/// Remet en file les traductions en cours du modèle principal (il change) ; celles du modèle de
/// secours continuent (0.18.0).
fn requeue_primary(busy: &mut HashMap<u64, Work>, queue: &mut VecDeque<Job>) {
    let ids: Vec<u64> = busy.iter().filter(|(_, w)| !w.relief).map(|(k, _)| *k).collect();
    for id in ids {
        if let Some(w) = busy.remove(&id) {
            queue.push_front(w.job);
        }
    }
}

/// Barreaux plus rapides que `cur` (0.18.0) : étapes suivantes de la chaîne au même endroit (carte
/// ou processeur), installées, d'un modèle de rang plus bas, une par modèle, du plus proche au plus
/// rapide.
pub fn lower_rungs(plan: &Plan, cur: usize, installed: &dyn Fn(&Candidate) -> bool) -> Vec<crate::charge::Rung> {
    let Some(c) = plan.step(cur) else { return Vec::new() };
    let mut out: Vec<crate::charge::Rung> = Vec::new();
    let mut seen: Vec<&str> = vec![c.model.id];
    for p in cur + 1..plan.chain.len() {
        if let Some(q) = plan.step(p) {
            if q.place == c.place && q.model.quality < c.model.quality && installed(q) && !seen.contains(&q.model.id) {
                seen.push(q.model.id);
                out.push(crate::charge::Rung { pos: p, latency: rung_latency(q) });
            }
        }
    }
    out.sort_by_key(|r| std::cmp::Reverse(plan.step(r.pos).map_or(0, |q| q.model.quality)));
    out
}

/// Barreau juste au-dessus de `cur`, sans dépasser le haut de l'échelle `home` (0.18.0).
pub fn upper_rung(plan: &Plan, cur: usize, home: Option<usize>, installed: &dyn Fn(&Candidate) -> bool) -> Option<crate::charge::Rung> {
    let c = plan.step(cur)?;
    let h = plan.step(home?)?;
    (0..plan.chain.len())
        .filter_map(|p| plan.step(p).map(|q| (p, q)))
        .filter(|(_, q)| q.place == c.place && q.model.quality > c.model.quality && q.model.quality <= h.model.quality && installed(q))
        .min_by_key(|(_, q)| q.model.quality)
        .map(|(p, q)| crate::charge::Rung { pos: p, latency: rung_latency(q) })
}

/// Temps d'un message estimé par la chaîne (borné : une étape jugée impossible compte 10 s).
fn rung_latency(c: &Candidate) -> f64 {
    if c.latency.is_finite() && c.latency > 0.0 {
        c.latency.min(10.0)
    } else {
        10.0
    }
}

fn available(plan: &Plan, running: Option<&Running>, free: u64) -> u64 {
    free + running.and_then(|r| plan.step(r.pos)).filter(|c| c.place == Place::Gpu).map_or(0, |c| c.footprint)
}

fn worker(cfg: Config, jobs: Receiver<Job>, ev: Sender<Event>) {
    let (mut plan, key) = plan_with_choice(&cfg, None);
    let models = cfg.models.clone();
    let installed = move |c: &Candidate| catalog::installed_in(&models, c.model);
    let models2 = cfg.models.clone();
    let installed_model = move |m: &catalog::Model| catalog::installed_in(&models2, m);
    // Mémoire vidéo gérée en jeu (0.14.2) : premier modèle choisi une fois le joueur en jeu, le
    // meilleur qui tient alors ; descente près de la saturation, remontée quand la place revient.
    let mut gov = crate::gouverneur::Governor::new(plan.card.as_ref().map_or(0, |c| c.dedicated));
    IN_WORLD.store(false, std::sync::atomic::Ordering::Relaxed);
    let started = Instant::now();
    let mut chosen = false;
    let mut gfx_seen = gfx();
    let mut near = false;
    let mut pos = (0..plan.chain.len()).find(|&p| plan.step(p).is_some_and(&installed));
    // Mesures en jeu (0.14) et proposition d'un modèle supérieur, une par session au plus.
    let mut session = crate::mesures::Session::new(key.clone(), Instant::now());
    let mut merged_at = Instant::now();
    let mut proposal: Option<crate::conseil::Proposal> = None;
    let mut proposed = false;
    let mut mem = match &cfg.phrases {
        Some(p) => Memory::load(p, 50_000),
        None => Memory::new(50_000),
    };
    let (res_tx, res_rx) = mpsc::channel::<(u64, Result<Vec<String>, String>)>();
    let mut queue: VecDeque<Job> = VecDeque::new();
    // Messages reçus différés (0.18.0) : jamais abandonnés tant que leur ligne peut être visible.
    let mut deferred: VecDeque<Job> = VecDeque::new();
    let mut busy: HashMap<u64, Work> = HashMap::new();
    let mut running: Option<Running> = None;
    let mut next_wave = Instant::now();
    let mut lat: VecDeque<f64> = VecDeque::new();
    // Mémoire vidéo surveillée pendant le jeu (0.12.6).
    let mut vram_at = Instant::now();
    let mut detour: Option<Detour> = None;
    let mut detour_failed: HashMap<String, Instant> = HashMap::new();
    // Bascule selon le nombre de messages à traduire (0.18.0), sans avis au joueur.
    let mut charge = crate::charge::Charge::new();
    // Prochain chargement dû à une bascule automatique (charge, langue) : sans notification.
    let mut quiet = false;
    // Chargement du modèle principal dans un fil à part (0.18.0) : position et résultat attendu.
    let mut loading: Option<(usize, Receiver<Result<Running, (Failure, String)>>)> = None;
    // Modèle de secours (0.18.0) : le rapide de la catégorie low, gardé chargé à côté (port
    // suivant) ; il traduit pendant les chargements du principal et quand le lot déborde.
    let mut relief: Option<Running> = None;
    let mut relief_gpu = false;
    let mut relief_loading: Option<(bool, Receiver<Result<Running, (Failure, String)>>)> = None;
    let mut relief_retry = Instant::now() + Duration::from_secs(5);
    let mut relief_wave = Instant::now();
    let relief_port = cfg.port.wrapping_add(1);
    let relief_log = cfg.log.with_file_name("traduction-secours.log");
    let say = |s: String| {
        let _ = ev.send(Event::Status(s));
    };
    let done = |id: u64, result: Result<String, String>, secs: f64, cached: bool| {
        let _ = ev.send(Event::Done { id, result, secs, cached });
    };
    say(format!("{} phrases déjà traduites en mémoire", mem.len()));
    if pos.is_none() {
        say(format!(
            "aucun modèle de la chaîne n'est installé ({}) : messages laissés tels quels",
            plan.downloads.iter().map(|m| m.name).collect::<Vec<_>>().join(", ")
        ));
    }
    loop {
        // Commandes : téléchargement fini, proposition acceptée ou écartée (bascules hors combat).
        for c in take_controls(in_combat()) {
            let mut replan = false;
            match c {
                Control::Refuse => {
                    if let Some(p) = proposal.take() {
                        crate::conseil::refuse(&key, &p.key());
                        say(format!("{} {} : proposition écartée, elle ne reviendra pas", p.model.name, p.place.label()));
                    }
                }
                Control::Accept => {
                    if let Some(p) = proposal.take() {
                        if catalog::installed_in(&cfg.models, p.model) {
                            crate::conseil::set_choice(&key, Some((p.model, p.place)));
                            say(format!("{} {} : essai demandé par le joueur", p.model.name, p.place.label()));
                            replan = true;
                        } else {
                            say(format!("{} : téléchargement avant l'essai ({})", p.model.name, catalog::go(p.model.size)));
                            crate::telechargements::want_for_trial(cfg.models.clone(), p.model, p.place);
                        }
                    }
                }
                Control::Prefer(id, place) => {
                    if let Some(m) = catalog::by_id(id) {
                        crate::conseil::set_choice(&key, Some((m, place)));
                        say(format!("{} {} : téléchargé, essai demandé par le joueur", m.name, place.label()));
                    }
                    replan = true;
                }
                Control::Replan => replan = true,
            }
            if replan {
                detour = None;
                charge.reset();
                let free = bench::vram_sample().map(|(f, _, _)| available(&plan, running.as_ref(), f));
                plan = plan_with_choice(&cfg, Some(&key)).0;
                let best = gov.best_fit(&gov_steps(&plan, &installed), free, Instant::now());
                let current = running.as_ref().and_then(|r| r.label.clone());
                let wanted = best.and_then(|b| plan.step(b)).map(|c| c.label());
                if running.is_none() || current != wanted {
                    if running.take().is_some() {
                        requeue_primary(&mut busy, &mut queue);
                        lat.clear();
                    }
                    pos = best;
                    if let Some(w) = wanted {
                        say(format!("meilleur modèle disponible : {w}"));
                    }
                } else if let (Some(r), Some(b)) = (running.as_mut(), best) {
                    // Même modèle : sa place dans la nouvelle chaîne.
                    r.pos = b;
                    pos = Some(b);
                }
            }
        }
        // Premier modèle, une fois le joueur en jeu (ou un message à traduire) :
        // - première fois dans ces conditions (version du jeu, définition ; aucune mesure dans
        //   `mesures.tsv`) : règle de la première installation, WoW compté 7 Go ;
        // - ensuite : la mémoire vidéo réellement libre en jeu (à l'écran de connexion, WoW en
        //   prend bien moins). Puis le gouverneur monte ou descend d'après les relevés.
        if !chosen {
            let ready = IN_WORLD.load(std::sync::atomic::Ordering::Relaxed)
                || !queue.is_empty()
                || started.elapsed() >= Duration::from_secs(120);
            if ready {
                chosen = true;
                let steps = gov_steps(&plan, &installed);
                let first = crate::mesures::load(&key).is_none();
                let room = plan.card.as_ref().map(|c| first_install_room(c.dedicated, c.others()));
                let measured = bench::vram_sample().map(|(free, _, _)| free);
                let (avail, why) = match (first, room, measured) {
                    (true, Some(r), _) => (Some(r), format!("première fois ici : WoW compté {} (règle), {} pour le modèle", crate::hw::gib(catalog::WOW_VRAM_REFERENCE), crate::hw::gib(r))),
                    (_, _, Some(f)) => (Some(f), format!("mémoire vidéo libre en jeu : {}", crate::hw::gib(f))),
                    _ => (None, "mémoire vidéo inconnue".to_string()),
                };
                let fit = gov.best_fit(&steps, avail, Instant::now());
                if fit.is_some() {
                    pos = fit;
                }
                say(format!(
                    "{why} (seuil de saturation {}) ; ensuite, les relevés en jeu font monter ou descendre le modèle",
                    crate::hw::gib(gov.saturation())
                ));
            }
        }
        // (Re)lancement sur l'étape courante, dans un fil à part (0.18.0) : pendant le chargement,
        // le modèle de secours traduit.
        if running.is_none() && chosen && loading.is_none() {
            if let Some(p) = pos {
                say(format!("chargement de {}", step_label(&plan, p)));
                match prepare(&cfg, &plan, p, cfg.port, cfg.log.clone(), true) {
                    Ok(sp) => loading = Some((p, spawn_launch(sp))),
                    Err((f, why)) => {
                        let c = plan.step(p).unwrap();
                        note(c, f, &why);
                        pos = plan.fallback_if(p, f, &installed);
                        say(format!("{} : {why} ; repli", c.label()));
                        continue;
                    }
                }
            }
        }
        let landed = match loading.as_ref().map(|(p, rx)| (*p, rx.try_recv())) {
            Some((p, Ok(res))) => Some((p, res)),
            Some((_, Err(mpsc::TryRecvError::Disconnected))) => {
                loading = None;
                None
            }
            _ => None,
        };
        if let Some((p, res)) = landed {
            loading = None;
            match res {
                // Étape changée pendant le chargement : ce modèle n'est plus voulu.
                Ok(_) if pos != Some(p) || running.is_some() => {}
                Ok(r) => {
                    // Bascule automatique (charge, langue) : journal seulement, pas d'avis en jeu.
                    let tag = if std::mem::take(&mut quiet) { "prêt (bascule automatique)" } else { "prêt" };
                    say(format!("{tag} : {}", step_label(&plan, p)));
                    if let Some(c) = plan.step(p) {
                        catalog::write_loaded(c.model.id);
                    }
                    lat.clear();
                    running = Some(r);
                }
                Err(_) if pos != Some(p) => {}
                Err((f, why)) => {
                    let c = plan.step(p).unwrap();
                    // Modèle de détour qui ne se charge pas : retour au modèle d'avant, détour
                    // pas réessayé avant 10 min.
                    if detour.as_ref().is_some_and(|d| d.target == p) {
                        detour_failed.insert(c.label(), Instant::now());
                        pos = detour.take().and_then(|d| d.home);
                        say(format!("{} : {why} ; détour abandonné, retour au modèle d'avant", c.label()));
                        continue;
                    }
                    let mut again = String::new();
                    if f == Failure::Memory {
                        // Saturation au chargement : le secours sur la carte d'abord (il est
                        // facultatif), puis mis de côté un moment, pas interdit.
                        if relief_gpu && relief.take().is_some() {
                            relief_retry = Instant::now() + Duration::from_secs(300);
                            say(format!("{} : {why} ; modèle de secours déchargé pour lui laisser la place", c.label()));
                            continue;
                        }
                        let d = gov.saturated(&c.label(), Instant::now());
                        pos = gov.lighter(&gov_steps(&plan, &installed), p, Instant::now());
                        again = format!(" (repris au plus tôt dans {} min si la place revient)", d.as_secs() / 60);
                    } else {
                        note(c, f, &why);
                        drop_choice(&key, c);
                        pos = plan.fallback_if(p, f, &installed);
                    }
                    say(match pos {
                        Some(q) => format!("{} : {why} ; repli sur {}{again}", c.label(), step_label(&plan, q)),
                        None => format!("{} : {why} ; plus aucune étape possible, messages laissés tels quels{again}", c.label()),
                    });
                    continue;
                }
            }
        }
        // Modèle de secours (0.18.0) : chargé une fois le principal prêt, hors combat, si ce n'est
        // pas déjà lui ; sur la carte s'il y a la place, sinon sur le processeur.
        if let Some(rl) = relief.as_mut() {
            if let Ok(Some(st)) = rl.child.try_wait() {
                relief = None;
                relief_retry = Instant::now() + Duration::from_secs(60);
                let ids: Vec<u64> = busy.iter().filter(|(_, w)| w.relief).map(|(k, _)| *k).collect();
                for id in ids {
                    if let Some(w) = busy.remove(&id) {
                        queue.push_front(w.job);
                    }
                }
                say(format!("[secours] le modèle de secours s'est arrêté ({st})"));
            }
        }
        let relief_landed = match relief_loading.as_ref().map(|(g, rx)| (*g, rx.try_recv())) {
            Some((g, Ok(res))) => Some((g, res)),
            Some((_, Err(mpsc::TryRecvError::Disconnected))) => {
                relief_loading = None;
                None
            }
            _ => None,
        };
        if let Some((g, res)) = relief_landed {
            relief_loading = None;
            match res {
                Ok(r) => {
                    say(format!("[secours] prêt : {}", r.label.clone().unwrap_or_default()));
                    relief_gpu = g;
                    relief = Some(r);
                }
                Err((_, why)) => {
                    relief_retry = Instant::now() + Duration::from_secs(300);
                    say(format!("[secours] pas de modèle de secours pour le moment ({why})"));
                }
            }
        }
        let primary_model = running.as_ref().and_then(|r| plan.step(r.pos)).map(|c| (c.model.id, c.place));
        let low_installed = installed_model(&catalog::LOW_PACK);
        // Principal déjà le rapide de la catégorie low : le secours ne servirait à rien.
        if let (Some((id, place)), true) = (primary_model, relief.is_some()) {
            if id == catalog::LOW_PACK.id && (place == Place::Gpu) == relief_gpu {
                relief = None;
                let ids: Vec<u64> = busy.iter().filter(|(_, w)| w.relief).map(|(k, _)| *k).collect();
                for id in ids {
                    if let Some(w) = busy.remove(&id) {
                        queue.push_front(w.job);
                    }
                }
            }
        }
        if chosen
            && relief.is_none()
            && relief_loading.is_none()
            && Instant::now() >= relief_retry
            && low_installed
            && !in_combat()
            && primary_model.is_some_and(|(id, _)| id != catalog::LOW_PACK.id)
        {
            relief_retry = Instant::now() + Duration::from_secs(60);
            let step_at = |pl: Place| (0..plan.chain.len()).find(|&p| plan.step(p).is_some_and(|c| c.model.id == catalog::LOW_PACK.id && c.place == pl));
            let head = crate::gouverneur::headroom(plan.card.as_ref().map_or(0, |c| c.dedicated));
            let gpu_ok = step_at(Place::Gpu).and_then(|p| plan.step(p)).is_some_and(|c| {
                bench::vram_sample().is_some_and(|(free, _, _)| free >= c.footprint + 2 * head)
            });
            // Sur le processeur seulement si le principal est sur la carte : deux modèles sur le
            // processeur se disputeraient ses cœurs (et ceux de WoW).
            let primary_cpu = primary_model.is_some_and(|(_, pl)| pl == Place::Cpu);
            let target = if gpu_ok {
                step_at(Place::Gpu).map(|p| (p, true))
            } else if !primary_cpu {
                step_at(Place::Cpu).map(|p| (p, false))
            } else {
                None
            };
            if let Some((p, g)) = target {
                if let Ok(sp) = prepare(&cfg, &plan, p, relief_port, relief_log.clone(), false) {
                    say(format!("[secours] chargement de {}", plan.step(p).map(|c| c.label()).unwrap_or_default()));
                    relief_loading = Some((g, spawn_launch(sp)));
                }
            }
        }
        // Demandes nouvelles ; un brouillon remplace les brouillons plus anciens de sa saisie.
        let mut fresh: Vec<Job> = Vec::new();
        match jobs.recv_timeout(Duration::from_millis(30)) {
            Ok(j) => fresh.push(j),
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
        fresh.extend(jobs.try_iter());
        for j in fresh {
            if j.ask.priority == Priority::Received {
                session.message(Instant::now());
                charge.arrival(Instant::now());
            }
            if let (Priority::Draft, Some(g)) = (j.ask.priority, j.ask.group) {
                while let Some(k) = queue.iter().position(|q| q.ask.priority == Priority::Draft && q.ask.group == Some(g)) {
                    let old = queue.remove(k).unwrap();
                    done(old.id, Err("remplacé".into()), 0.0, false);
                }
            }
            queue.push_back(j);
        }
        // Résultats des traductions en cours.
        for (id, r) in res_rx.try_iter() {
            let Some(mut w) = busy.remove(&id) else { continue };
            let secs = w.started.elapsed().as_secs_f64();
            match r {
                Ok(outs) => {
                    let q = if w.relief { relief.as_ref().map_or(1, |r| r.quality) } else { running.as_ref().map_or(1, |r| r.quality) };
                    let mut it = outs.into_iter();
                    for (k, p) in w.pieces.iter().enumerate() {
                        if w.outs[k].is_none() {
                            let t = it.next().unwrap_or_default();
                            mem.put(p, w.job.ask.src, w.job.ask.tgt, &t, q);
                            w.outs[k] = Some(t);
                        }
                    }
                    done(id, Ok(w.text()), secs, false);
                    // Temps du modèle principal seulement (celui que la bascule règle).
                    if !w.relief {
                        lat.push_back(secs);
                        if lat.len() > 10 {
                            lat.pop_front();
                        }
                        if let (Some(r), true) = (running.as_ref(), lat.len() >= 3) {
                            charge.measured(r.pos, median(&lat));
                        }
                    }
                }
                Err(e) => {
                    let srv = if w.relief { relief.as_mut() } else { running.as_mut() };
                    let dead = srv.is_none_or(|r| matches!(r.child.try_wait(), Ok(Some(_))));
                    if dead {
                        // Remis en tête : traduit par l'étape suivante.
                        queue.push_front(w.job);
                    } else {
                        done(id, Err(e), secs, false);
                    }
                }
            }
        }
        // Le serveur est-il toujours là ?
        if let Some(r) = running.as_mut() {
            if let Ok(Some(st)) = r.child.try_wait() {
                let p = r.pos;
                running = None;
                requeue_primary(&mut busy, &mut queue);
                detour = None;
                charge.reset();
                let c = plan.step(p).unwrap();
                let why = format!("le serveur de traduction s'est arrêté ({st})");
                note(c, Failure::Crash, &why);
                drop_choice(&key, c);
                pos = plan.fallback_if(p, Failure::Crash, &installed);
                say(format!("{} : {why} ; repli", c.label()));
                continue;
            }
        }
        // Trop lent en jeu : étape suivante, plus rapide.
        let m = median(&lat);
        if lat.len() == 10 && m > catalog::MAX_LATENCY {
            if let Some(r) = running.take() {
                detour = None;
                charge.reset();
                let c = plan.step(r.pos).unwrap();
                note(c, Failure::Slow, &format!("latence médiane {m:.2} s;latence={m:.2}"));
                drop_choice(&key, c);
                pos = plan.fallback_if(r.pos, Failure::Slow, &installed);
                say(format!("{} : trop lent en jeu ({m:.1} s par message) ; repli", c.label()));
                requeue_primary(&mut busy, &mut queue);
                lat.clear();
                continue;
            }
        }
        // Réglages graphiques de WoW changés (addon 0.14.2) : la place est réévaluée tout de suite.
        let g = gfx();
        if g != gfx_seen {
            if g != 0 {
                gov.graphics_changed();
                say("réglages graphiques de WoW modifiés : place du modèle réévaluée".into());
                vram_at = Instant::now().checked_sub(VRAM_CHECK).unwrap_or_else(Instant::now);
            }
            gfx_seen = g;
        }
        // Mémoire vidéo pendant le jeu (0.14.2, module `gouverneur`) : plus de réserve fixe. Près
        // de la saturation, une étape plus légère (même en combat : la mémoire revient au jeu) ;
        // hors combat, l'étape supérieure quand la place revient (une minute de suite).
        if vram_at.elapsed() >= if near { VRAM_CHECK_NEAR } else { VRAM_CHECK } {
            vram_at = Instant::now();
            let sample = bench::vram_sample();
            // Mesures en jeu : WoW ouvert, modèle chargé.
            match (sample, running.as_ref()) {
                (Some((free, wow, true)), Some(r)) => {
                    let fp = plan.step(r.pos).filter(|c| c.place == Place::Gpu).map_or(0, |c| c.footprint);
                    session.sample(Instant::now(), free, wow, fp, context() & CTX_INSTANCE != 0);
                }
                _ => session.pause(),
            }
            if merged_at.elapsed() >= Duration::from_secs(60) {
                merged_at = Instant::now();
                if let Some(o) = session.merge_into(crate::mesures::load(&key), catalog::now_secs()) {
                    let _ = crate::mesures::save(&o);
                    if !proposed && !in_combat() {
                        let active = running.as_ref().and_then(|r| plan.step(r.pos));
                        let refused = |w: &str| crate::conseil::refused(&key, w);
                        if let Some(p) = crate::conseil::propose(&plan, active, &o, &refused, &installed_model) {
                            proposed = true;
                            say(format!("proposition : {} {} ({})", p.model.name, p.place.label(), p.reason));
                            proposal = Some(p.clone());
                            let _ = ev.send(Event::Propose(p));
                        }
                    }
                }
            }
            if let (Some((free, _, true)), true) = (sample, chosen) {
                let steps = gov_steps(&plan, &installed);
                let cur = running.as_ref().map(|r| r.pos);
                let on_gpu = cur.and_then(|p| steps.get(p)).is_some_and(|s| s.gpu);
                near = on_gpu && free < 2 * crate::gouverneur::headroom(plan.card.as_ref().map_or(0, |c| c.dedicated));
                let mv = gov.sample(&steps, cur, free, in_combat(), Instant::now());
                let from = cur.and_then(|p| steps.get(p)).map(|s| s.label.clone()).unwrap_or_else(|| "aucun modèle".into());
                let to = |t: Option<usize>| t.and_then(|p| plan.step(p)).map_or("aucun modèle (le jeu passe d'abord)".to_string(), |_| step_label(&plan, t.unwrap()));
                let change = match mv {
                    crate::gouverneur::Move::Stay => None,
                    crate::gouverneur::Move::Down(t) => {
                        Some((t, format!("mémoire vidéo presque pleine ({} libres) : {from} -> {}", crate::hw::gib(free), to(t))))
                    }
                    crate::gouverneur::Move::Up(t) => Some((
                        Some(t),
                        format!("place revenue dans la mémoire vidéo ({} libres) : {from} -> {}", crate::hw::gib(free), to(Some(t))),
                    )),
                };
                // Près de la saturation, le secours sur la carte part d'abord (il est facultatif).
                if let (crate::gouverneur::Move::Down(_), true, true) = (mv, relief_gpu, relief.is_some()) {
                    relief = None;
                    relief_retry = Instant::now() + Duration::from_secs(300);
                    let ids: Vec<u64> = busy.iter().filter(|(_, w)| w.relief).map(|(k, _)| *k).collect();
                    for id in ids {
                        if let Some(w) = busy.remove(&id) {
                            queue.push_front(w.job);
                        }
                    }
                    say(format!("[secours] mémoire vidéo presque pleine ({} libres) : modèle de secours déchargé", crate::hw::gib(free)));
                    continue;
                }
                if let Some((t, msg)) = change {
                    detour = None;
                    charge.reset();
                    say(msg);
                    if running.take().is_some() {
                        requeue_primary(&mut busy, &mut queue);
                        lat.clear();
                    }
                    pos = t;
                    continue;
                }
            }
        }
        let now = Instant::now();
        // Messages reçus qui ne seraient plus prêts à temps : affichés tels quels, tout de suite.
        let expected = Duration::from_secs_f64(if lat.is_empty() { 1.5 } else { median(&lat) });
        let gap = Duration::from_secs_f64(running.as_ref().map_or(0.0, |r| r.gap));
        let wave_busy = busy.values().any(|w| w.job.ask.priority == Priority::Received);
        for k in overdue(&queue, now, expected, next_wave, wave_busy, gap).into_iter().rev() {
            let j = queue.remove(k).unwrap();
            // Différé (0.18.0) : la ligne s'affiche telle quelle, la traduction suivra.
            let _ = ev.send(Event::Deferred { id: j.id });
            deferred.push_back(j);
        }
        while deferred.len() > DEFERRED_CAP || deferred.front().is_some_and(|j| now.saturating_duration_since(j.queued) > DEFERRED_MAX) {
            let j = deferred.pop_front().unwrap();
            done(j.id, Err("trop ancien".into()), 0.0, false);
        }
        // File des messages reçus vide : le plus récent des différés y repart (horloge remise à
        // zéro : il n'est pas aussitôt redifféré).
        if !queue.iter().any(|j| j.ask.priority == Priority::Received) {
            if let Some(mut j) = deferred.pop_back() {
                j.queued = now;
                queue.push_back(j);
            }
        }
        // Détour (0.17.6) : langue que le modèle actif ne sait pas traduire (hors combat) ; retour
        // au modèle d'avant une minute après le dernier message dans une telle langue.
        if let Some(r) = running.as_ref() {
            let active = plan.step(r.pos).map(|c| c.model);
            let home_model = match &detour {
                Some(d) => d.home.and_then(|h| plan.step(h)).map(|c| c.model),
                None => active,
            };
            let unsupported = |m: &catalog::Model| {
                queue.iter().chain(busy.values().map(|w| &w.job)).find(|j| !m.langs.covers(j.ask.src, j.ask.tgt)).map(|j| (j.ask.src, j.ask.tgt))
            };
            let need = home_model.and_then(unsupported);
            match detour.as_mut() {
                None => {
                    if let (Some((src, tgt)), false) = (need, in_combat()) {
                        detour_failed.retain(|_, t| t.elapsed() < DETOUR_BAN);
                        let free = bench::vram_sample().map(|(f, _, _)| available(&plan, Some(r), f));
                        let banned = |l: &str| detour_failed.contains_key(l);
                        if let Some(q) = detour_target(&plan, r.pos, src, tgt, &installed, free, &banned) {
                            let from = plan.step(r.pos).map(|c| c.label()).unwrap_or_default();
                            say(format!(
                                "{} -> {} : {from} ne traduit pas cette langue ; bascule sur {} le temps de ces messages, puis retour",
                                src.to_uppercase(),
                                tgt.to_uppercase(),
                                step_label(&plan, q)
                            ));
                            detour = Some(Detour { home: Some(r.pos), target: q, last_need: now });
                            charge.reset();
                            quiet = true;
                            running = None;
                            requeue_primary(&mut busy, &mut queue);
                            lat.clear();
                            pos = Some(q);
                            continue;
                        }
                    }
                }
                Some(d) => {
                    if need.is_some() {
                        d.last_need = now;
                    } else if now.saturating_duration_since(d.last_need) >= DETOUR_STAY && busy.is_empty() {
                        let home = d.home;
                        detour = None;
                    charge.reset();
                        say(format!(
                            "plus de message dans une langue que le modèle d'avant ne traduit pas : retour sur {}",
                            home.map(|h| step_label(&plan, h)).unwrap_or_else(|| "le modèle d'avant".into())
                        ));
                        running = None;
                        lat.clear();
                        pos = home;
                        quiet = true;
                        continue;
                    }
                }
            }
        }
        // Bascule selon la charge (0.18.0) : le modèle suit le lot de messages à traduire, presque
        // en temps réel, sans rien annoncer sur le jeu. Descente directe au barreau qui vide le lot
        // à temps ; remontée d'un barreau à la fois quand le chat se calme. Le secours traduit
        // pendant les chargements.
        if let (Some(r), None, None) = (running.as_ref(), detour.as_ref(), loading.as_ref()) {
            let pending = queue.iter().chain(busy.values().map(|w| &w.job)).filter(|j| j.ask.priority == Priority::Received).count() + deferred.len();
            if let Some(c) = plan.step(r.pos) {
                let cur = crate::charge::Rung { pos: r.pos, latency: rung_latency(c) };
                let below = lower_rungs(&plan, r.pos, &installed);
                let above = upper_rung(&plan, r.pos, charge.home(), &installed);
                let target = match charge.decide(cur, &below, above, pending, PARALLEL, in_combat(), now) {
                    crate::charge::Switch::Stay => None,
                    crate::charge::Switch::Down(t) => {
                        say(format!(
                            "[charge] {pending} message(s) en attente ({:.1} par seconde) : {} -> {}",
                            charge.rate(now),
                            step_label(&plan, r.pos),
                            step_label(&plan, t)
                        ));
                        Some(t)
                    }
                    crate::charge::Switch::Up(t) => {
                        say(format!("[charge] chat plus calme : {} -> {}", step_label(&plan, r.pos), step_label(&plan, t)));
                        Some(t)
                    }
                };
                if let Some(t) = target {
                    running = None;
                    requeue_primary(&mut busy, &mut queue);
                    lat.clear();
                    pos = Some(t);
                    quiet = true;
                    continue;
                }
            }
        }
        if running.is_none() && relief.is_none() {
            // Premier modèle pas encore choisi, ou un chargement en cours : la file attend.
            if !chosen || loading.is_some() || relief_loading.is_some() || pos.is_some() {
                continue;
            }
            // Aucun modèle : rien ne sera traduit.
            for j in queue.drain(..) {
                done(j.id, Err("aucun modèle actif".into()), 0.0, false);
            }
            continue;
        }
        // Répartition (0.18.0) : le modèle principal prend ce qu'il peut (demandes du joueur
        // d'abord, puis les messages reçus du plus récent au plus ancien) ; le secours prend le
        // débordement des messages reçus, et tout pendant un chargement du principal.
        let f = focus();
        let mut chosen_jobs: Vec<(Job, bool)> = Vec::new();
        if let Some(r) = running.as_ref() {
            let primary_n = busy.values().filter(|w| !w.relief).count();
            let wave_ok = now >= next_wave && !busy.values().any(|w| !w.relief && w.job.ask.priority == Priority::Received);
            let mut picked = pick(&queue, PARALLEL.saturating_sub(primary_n), wave_ok);
            picked.sort_unstable_by(|a, b| b.cmp(a));
            let mut got: Vec<Job> = picked.into_iter().map(|k| queue.remove(k).unwrap()).collect();
            got.sort_by_key(|j| rank(j, f));
            if got.iter().any(|j| j.ask.priority == Priority::Received) {
                next_wave = now + Duration::from_secs_f64(r.gap);
            }
            chosen_jobs.extend(got.into_iter().map(|j| (j, false)));
        }
        if let Some(rl) = relief.as_ref() {
            let relief_n = busy.values().filter(|w| w.relief).count();
            let free = PARALLEL.saturating_sub(relief_n);
            if free > 0 && now >= relief_wave {
                let alone = running.is_none();
                let mut idx: Vec<usize> = (0..queue.len()).filter(|&i| alone || queue[i].ask.priority == Priority::Received).collect();
                idx.sort_by_key(|&i| rank(&queue[i], f));
                idx.truncate(free);
                idx.sort_unstable_by(|a, b| b.cmp(a));
                let got: Vec<Job> = idx.into_iter().map(|k| queue.remove(k).unwrap()).collect();
                if !got.is_empty() {
                    relief_wave = now + Duration::from_secs_f64(rl.gap);
                }
                chosen_jobs.extend(got.into_iter().map(|j| (j, true)));
            }
        }
        for (job, by_relief) in chosen_jobs {
            let Some(srv_run) = (if by_relief { relief.as_ref() } else { running.as_ref() }) else {
                queue.push_front(job);
                continue;
            };
            let mut w = Work::new(job, &mem, srv_run.quality);
            w.relief = by_relief;
            let missing = w.missing();
            if missing.is_empty() {
                done(w.job.id, Ok(w.text()), 0.0, true);
                continue;
            }
            let (srv, tx, id) = (srv_run.srv, res_tx.clone(), w.job.id);
            let (src, tgt) = (w.job.ask.src, w.job.ask.tgt);
            std::thread::spawn(move || {
                let r: Result<Vec<String>, String> = missing.iter().map(|p| translate_piece(srv, p, src, tgt)).collect();
                let _ = tx.send((id, r));
            });
            busy.insert(id, w);
        }
    }
}

/// Journal du serveur en usage réel.
pub fn log_path() -> PathBuf {
    crate::fonts::cache_root().join("traduction-serveur.log")
}

/// Mémoire des phrases traduites.
pub fn phrases_path() -> PathBuf {
    crate::fonts::cache_root().join("phrases.tsv")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: u64, priority: Priority, age_ms: u64) -> Job {
        Job {
            id,
            ask: Ask { text: format!("m{id}"), src: "de", tgt: "fr", priority, group: None, game: 0 },
            queued: Instant::now() - Duration::from_millis(age_ms),
        }
    }

    #[test]
    fn first_install_counts_wow_at_7_gb_then_measures_decide() {
        use crate::gouverneur::{Governor, Step};
        const GIB: u64 = 1 << 30;
        let s = |label: &str, gpu: bool, fp: u64| Step { label: label.into(), gpu, footprint: fp, usable: true };
        let steps = [
            s("7B carte", true, 46 * GIB / 10),
            s("4B carte", true, 285 * GIB / 100),
            s("1.7B carte", true, 115 * GIB / 100),
            s("1.7B processeur", false, 0),
        ];
        let g = Governor::new(16 * GIB);
        let now = Instant::now();
        // Carte de 16 Go, 1,4 Go pris par les autres programmes, WoW compté 7 Go : 7,6 Go pour le
        // modèle -> le 7B (4,6 Go et 0,9 Go de marge pour remonter) à la première installation.
        let room = first_install_room(16 * GIB, 14 * GIB / 10);
        assert_eq!(room / (GIB / 10), 76);
        assert_eq!(g.best_fit(&steps, Some(room), now), Some(0));
        // Carte de 8 Go : 0,6 Go -> sur le processeur d'abord ; les relevés le feront monter.
        assert_eq!(g.best_fit(&steps, Some(first_install_room(8 * GIB, 4 * GIB / 10)), now), Some(3));
        // Ensuite, la mémoire réellement libre décide (WoW au maximum : 1,2 Go libres).
        assert_eq!(g.best_fit(&steps, Some(12 * GIB / 10), now), Some(3));
    }

    #[test]
    fn player_requests_first_and_received_messages_by_waves() {
        let q: VecDeque<Job> = [
            job(1, Priority::Received, 900),
            job(2, Priority::Received, 800),
            job(3, Priority::Draft, 500),
            job(4, Priority::Send, 100),
            job(5, Priority::Received, 50),
        ]
        .into_iter()
        .collect();
        // Vague permise, 4 emplacements libres : envoi, brouillon, puis les deux reçus les plus
        // récents (0.18.0 : du plus récent au plus ancien).
        assert_eq!(pick_for(&q, 4, true, 0), vec![3, 2, 4, 1]);
        // Hors vague : seulement les demandes du joueur.
        assert_eq!(pick_for(&q, 4, false, 0), vec![3, 2]);
        assert_eq!(pick_for(&q, 1, true, 0), vec![3]);
        assert!(pick_for(&q, 0, true, 0).is_empty());
        // Plusieurs WoW (0.15.1) : à priorité égale, la fenêtre active passe devant, même avec des
        // messages plus récents ; sans fenêtre active, les demandes du joueur dans l'ordre et les
        // messages reçus du plus récent au plus ancien.
        let in_game = |id, p, age, game| Job { ask: Ask { game, ..job(id, p, age).ask }, ..job(id, p, age) };
        let q: VecDeque<Job> = [
            in_game(1, Priority::Received, 900, 1),
            in_game(2, Priority::Received, 800, 1),
            in_game(3, Priority::Received, 100, 2),
            in_game(4, Priority::Send, 50, 1),
            in_game(5, Priority::Send, 20, 2),
        ]
        .into_iter()
        .collect();
        // 0.17.7 : la fenêtre active (2) a un message reçu en attente ; ceux du jeu 1 attendent.
        assert_eq!(pick_for(&q, 5, true, 2), vec![4, 3, 2]);
        assert_eq!(pick_for(&q, 3, true, 1), vec![3, 4, 1]);
        assert_eq!(pick_for(&q, 5, true, 0), vec![3, 4, 2, 1, 0]);
        // Rien à traduire pour la fenêtre active : un seul message de fond par vague.
        let q: VecDeque<Job> = [in_game(1, Priority::Received, 900, 1), in_game(2, Priority::Received, 800, 1)].into_iter().collect();
        assert_eq!(pick_for(&q, 4, true, 2), vec![1]);
        assert_eq!(pick_for(&q, 4, true, 1), vec![1, 0]);
        // Un message reçu qui ne serait pas prêt avant 60 s n'est pas lancé.
        let expected = Duration::from_millis(1500);
        assert!(!too_late(&q[0], Instant::now(), expected));
        assert!(!too_late(&job(6, Priority::Received, 3000), Instant::now(), expected));
        assert!(too_late(&job(6, Priority::Received, 59_000), Instant::now(), expected));
        assert!(!too_late(&job(7, Priority::Send, 9000), Instant::now(), expected));
    }

    #[test]
    fn a_flood_of_received_messages_is_given_up_early() {
        let now = Instant::now();
        // 170 messages reçus d'un coup : 1,5 s par vague de 4. Les plus récents passent d'abord
        // (0.18.0) : 40 vagues (160 messages) finissent avant 60 s ; les 10 plus anciens non :
        // différés tout de suite (ligne affichée telle quelle, traduits ensuite).
        let q: VecDeque<Job> = (0..170).map(|i| job(i, Priority::Received, 0)).chain([job(999, Priority::Send, 0)]).collect();
        let late = overdue(&q, now, Duration::from_millis(1500), now, false, Duration::ZERO);
        assert_eq!(late, (0..10).collect::<Vec<_>>());
        // Une vague en cours et des vagues espacées de 15 s : quatre vagues passent.
        let late = overdue(&q, now, Duration::from_millis(1500), now, true, Duration::from_secs(15));
        assert_eq!(late, (0..154).collect::<Vec<_>>());
        // Peu de messages : rien n'est abandonné.
        let few: VecDeque<Job> = (0..3).map(|i| job(i, Priority::Received, 500)).collect();
        assert!(overdue(&few, now, Duration::from_millis(1500), now, false, Duration::ZERO).is_empty());
    }

    #[test]
    fn phrases_are_remembered_on_disk_and_reused() {
        let dir = std::env::temp_dir().join(format!("ct-mem-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("phrases.tsv");
        let _ = std::fs::remove_file(&path);
        let mut m = Memory::load(&path, 100);
        m.put("WTS [1]  pst", "en", "fr", "VDS [1] mp", 3);
        m.put("[2] [1] cheap, [3]", "en", "fr", "[2] [1] pas cher, [3]", 3);
        m.put("ty\tall", "en", "fr", "merci\nà tous", 1);
        // Relu à la partie suivante.
        let m = Memory::load(&path, 100);
        assert_eq!(m.get("WTS [1] pst", "en", "fr", 3), Some("VDS [1] mp"));
        assert_eq!(m.get("ty\tall", "en", "fr", 1), Some("merci\nà tous"));
        // Un modèle meilleur ne reprend pas la traduction d'un moins bon.
        assert_eq!(m.get("ty\tall", "en", "fr", 2), None);
        assert_eq!(m.get("WTS [1] pst", "en", "de", 1), None);
        // Le lien change, la phrase est la même : elle ressert.
        let w = Work::new(
            Job {
                id: 1,
                ask: Ask {
                    text: "WTS |cffa335ee|Hitem:2::::|h[Épée]|h|r cheap, pst".into(),
                    src: "en",
                    tgt: "fr",
                    priority: Priority::Received,
                    group: None,
                    game: 0,
                },
                queued: Instant::now(),
            },
            &m,
            3,
        );
        assert!(w.missing().is_empty());
        // Acronymes traduits par le dictionnaire (0.12.4), le reste par la mémoire.
        assert_eq!(w.text(), "Vends |cffa335ee|Hitem:2::::|h[Épée]|h|r pas cher, MP");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_language_the_active_model_cannot_translate_switches_to_one_that_can() {
        // 0.17.6 : modèle actif à 6 langues, message polonais : un modèle qui le traduit, d'abord
        // sur la carte s'il y tient, sinon sur le processeur ; rien s'il n'y en a pas. Depuis la
        // 0.17.8, tous les modèles traduisent les 23 langues : la bascule reste pour un modèle
        // limité à quelques langues.
        use crate::plan::{estimate, tests_support::pc, Conditions};
        assert!(catalog::Langs::Low.covers("de", "fr") && !catalog::Langs::Low.covers("pl", "fr"));
        assert!(catalog::Langs::All.covers("pl", "fr"));
        assert!(catalog::all().all(|m| m.langs.covers("pl", "fr")));
        let h = pc("AMD Radeon RX 6950 XT", 0x1002, 16, 8);
        let p = estimate(&h, &|_| None, &catalog::Trials::new(), Conditions { size: Some((3840, 1600)), ..Conditions::worst() });
        let label = |i: Option<usize>| i.and_then(|i| p.step(i)).map(|c| format!("{}/{}", c.model.id, c.place.code()));
        let low = (0..p.chain.len()).find(|&i| p.step(i).is_some_and(|c| c.model.id == "milmmt-46-1b")).unwrap();
        // Modèles MiLMMT-46 installés seulement (0.18.0 : Gemma 4 E4B passerait devant).
        let all = |c: &Candidate| c.model.id.starts_with("milmmt");
        let never = |_: &str| false;
        let gpu = detour_target(&p, low, "pl", "fr", &all, Some(16 * crate::hw::GIB), &never);
        assert_eq!(label(gpu).as_deref(), Some("milmmt-46-4b/gpu"));
        // Pas la place sur la carte : sur le processeur.
        assert_eq!(label(detour_target(&p, low, "pl", "fr", &all, Some(crate::hw::GIB), &never)).as_deref(), Some("milmmt-46-4b/cpu"));
        // Modèle de bascule en échec récent : écarté.
        let banned = |l: &str| l.contains("4B");
        assert_eq!(detour_target(&p, low, "pl", "fr", &all, Some(crate::hw::GIB), &banned).and_then(|i| p.step(i)).map(|c| c.model.id), Some("milmmt-46-1b"));
        // Seul le pack low installé : il ne bascule pas sur lui-même.
        let only_low = |c: &Candidate| c.model.id == "milmmt-46-1b" && c.place == p.step(low).unwrap().place;
        assert_eq!(detour_target(&p, low, "pl", "fr", &only_low, None, &never), None);
    }

    #[test]
    fn the_ladder_goes_down_by_quality_at_the_same_place_and_back_up_to_home() {
        // 0.18.0 : échelle de la bascule selon la charge, sur la carte de référence avec tous les
        // modèles installés (Gemma 4 E4B y passe sur le processeur, d'après l'estimation) : sous
        // E4B, MiLMMT-46 4B, Gemma 4 E2B, MiLMMT-46 1B, au même endroit ; au-dessus du 1B, E2B,
        // sans dépasser le haut de l'échelle.
        use crate::plan::{estimate, tests_support::pc, Conditions};
        let h = pc("AMD Radeon RX 6950 XT", 0x1002, 16, 8);
        let p = estimate(&h, &|_| None, &catalog::Trials::new(), Conditions { size: Some((2560, 1440)), cap: Some(60.0), ..Conditions::worst() });
        let at = |id: &str, place: Place| (0..p.chain.len()).find(|&i| p.step(i).is_some_and(|c| c.model.id == id && c.place == place));
        let all = |_: &Candidate| true;
        let ids = |v: Vec<crate::charge::Rung>| v.iter().map(|r| p.step(r.pos).unwrap().model.id).collect::<Vec<_>>();
        let names: Vec<String> = p.chain.iter().map(|&i| p.candidates[i].label()).collect();
        let e4 = at("gemma-4-e4b", Place::Cpu).unwrap_or_else(|| panic!("{names:?}"));
        assert_eq!(ids(lower_rungs(&p, e4, &all)), ["milmmt-46-4b", "gemma-4-e2b", "milmmt-46-1b"], "{names:?}");
        assert!(lower_rungs(&p, e4, &all).iter().all(|r| p.step(r.pos).unwrap().place == Place::Cpu));
        let g1 = at("milmmt-46-1b", Place::Cpu).unwrap();
        assert!(lower_rungs(&p, g1, &all).is_empty());
        let up = upper_rung(&p, g1, Some(e4), &all).unwrap();
        assert_eq!(p.step(up.pos).unwrap().model.id, "gemma-4-e2b");
        assert!(upper_rung(&p, g1, None, &all).is_none(), "déjà en haut de l'échelle : pas de remontée");
        let g4 = at("milmmt-46-4b", Place::Cpu).unwrap();
        assert!(upper_rung(&p, e4, Some(e4), &all).is_none());
        assert_eq!(p.step(upper_rung(&p, g4, Some(e4), &all).unwrap().pos).unwrap().model.id, "gemma-4-e4b");
        // Sur la carte : sous le 4B, E2B puis le 1B.
        let c4 = at("milmmt-46-4b", Place::Gpu).unwrap();
        assert_eq!(ids(lower_rungs(&p, c4, &all)), ["gemma-4-e2b", "milmmt-46-1b"]);
        // Gemma 4 E2B pas installé : sauté.
        let no_e2b = |c: &Candidate| c.model.id != "gemma-4-e2b";
        assert_eq!(ids(lower_rungs(&p, e4, &no_e2b)), ["milmmt-46-4b", "milmmt-46-1b"]);
    }

    #[test]
    fn messages_split_into_reusable_sentences() {
        assert_eq!(sentences("merci pour le groupe. bonne soirée !"), vec!["merci pour le groupe.", "bonne soirée !"]);
        assert_eq!(sentences("LF [1] pour [2], on part dans 10 min"), vec!["LF [1] pour [2], on part dans 10 min"]);
        assert_eq!(sentences("gg. :)"), vec!["gg. :)"]);
        assert_eq!(sentences("3.5 po chacun"), vec!["3.5 po chacun"]);
    }
}
