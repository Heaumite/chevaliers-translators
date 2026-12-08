//! Lecture à l'écran des lignes protégées (0.18.0).
//!
//! En combat (raid, donjon mythique), WoW rend certains messages « secrets » : aucun addon ne peut
//! lire leur texte, mais le jeu les affiche. L'application lit donc leurs pixels à l'écran (ses
//! propres fenêtres sont exclues des captures : elle voit le texte de WoW dessous), les reconnaît
//! (reconnaissance de texte de Windows, sur le PC, sans réseau), les traduit comme un message
//! reçu, et pose la traduction sur une plaque à la place de la ligne. Dès que la protection est
//! levée, l'addon relit les vraies lignes : elles reprennent le chemin habituel (texte exact,
//! traduit), et la plaque lue à l'écran disparaît d'elle-même.
//!
//! Ici, la partie commune (testée sous Linux) : empreinte d'une ligne capturée (pour ne pas la
//! relire tant qu'elle ne change pas), couleur de son texte, découpe « [Canal] [Nom] : message »,
//! choix entre plusieurs lectures, et suivi des lectures et traductions en cours. La capture et la
//! reconnaissance elles-mêmes sont dans `ocr_win.rs`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

/// Image capturée : BGRA, de haut en bas.
#[derive(Clone, Debug)]
pub struct Image {
    pub w: usize,
    pub h: usize,
    pub bgra: Vec<u8>,
}

impl Image {
    fn lum(&self, x: usize, y: usize) -> u32 {
        let i = (y * self.w + x) * 4;
        let (b, g, r) = (self.bgra[i] as u32, self.bgra[i + 1] as u32, self.bgra[i + 2] as u32);
        (r * 299 + g * 587 + b * 114) / 1000
    }

    /// Agrandie `k` fois (bilinéaire) : la reconnaissance de texte lit mieux des lettres d'au
    /// moins une trentaine de pixels de haut.
    pub fn upscale(&self, k: usize) -> Image {
        let k = k.max(1);
        if k == 1 || self.w == 0 || self.h == 0 {
            return self.clone();
        }
        let (w, h) = (self.w * k, self.h * k);
        let mut out = vec![0u8; w * h * 4];
        for y in 0..h {
            let fy = ((y as f32 + 0.5) / k as f32 - 0.5).clamp(0.0, (self.h - 1) as f32);
            let (y0, ty) = (fy.floor() as usize, fy.fract());
            let y1 = (y0 + 1).min(self.h - 1);
            for x in 0..w {
                let fx = ((x as f32 + 0.5) / k as f32 - 0.5).clamp(0.0, (self.w - 1) as f32);
                let (x0, tx) = (fx.floor() as usize, fx.fract());
                let x1 = (x0 + 1).min(self.w - 1);
                for c in 0..4 {
                    let p = |xx: usize, yy: usize| self.bgra[(yy * self.w + xx) * 4 + c] as f32;
                    let v = p(x0, y0) * (1.0 - tx) * (1.0 - ty) + p(x1, y0) * tx * (1.0 - ty) + p(x0, y1) * (1.0 - tx) * ty + p(x1, y1) * tx * ty;
                    out[(y * w + x) * 4 + c] = v.round() as u8;
                }
            }
        }
        Image { w, h, bgra: out }
    }
}

/// Luminosité au-dessus de laquelle un pixel peut être de l'encre (texte de WoW, clair et cerné
/// de noir).
const INK_MIN: u32 = 110;

/// Ligne assez visible pour être lue (pas effacée, pas vide).
pub fn has_ink(img: &Image) -> bool {
    if img.w == 0 || img.h == 0 {
        return false;
    }
    let n = (0..img.h).flat_map(|y| (0..img.w).map(move |x| (x, y))).filter(|&(x, y)| img.lum(x, y) >= INK_MIN).count();
    n >= 12
}

/// Empreinte d'une ligne capturée : les pixels clairs (l'encre), seuillés par rapport au plus clair
/// de la ligne, sur une grille de 2 pixels. Elle ne change pas quand la ligne s'efface doucement
/// (seuil relatif) ; elle change quand le texte change.
pub fn signature(img: &Image) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |v: u64| {
        h ^= v;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    eat(img.w as u64);
    eat(img.h as u64);
    let max = (0..img.h).flat_map(|y| (0..img.w).map(move |x| (x, y))).map(|(x, y)| img.lum(x, y)).max().unwrap_or(0);
    let thr = (max * 6 / 10).max(INK_MIN);
    for y in (0..img.h).step_by(2) {
        let mut bits: u64 = 0;
        for (k, x) in (0..img.w).step_by(2).enumerate() {
            if img.lum(x, y) >= thr {
                bits ^= 1u64 << (k % 64);
            }
            if k % 64 == 63 {
                eat(bits);
                bits = 0;
            }
        }
        eat(bits);
    }
    h
}

/// Couleur du texte : moyenne des pixels les plus clairs (couleur du canal de WoW).
pub fn ink_color(img: &Image) -> [u8; 3] {
    let mut px: Vec<(u32, [u8; 3])> = (0..img.h)
        .flat_map(|y| (0..img.w).map(move |x| (x, y)))
        .map(|(x, y)| {
            let i = (y * img.w + x) * 4;
            (img.lum(x, y), [img.bgra[i + 2], img.bgra[i + 1], img.bgra[i]])
        })
        .filter(|(l, _)| *l >= INK_MIN)
        .collect();
    if px.is_empty() {
        return [255, 255, 255];
    }
    px.sort_by_key(|(l, _)| std::cmp::Reverse(*l));
    let top = &px[..(px.len() / 3).max(1)];
    let mut sum = [0u32; 3];
    for (_, c) in top {
        for k in 0..3 {
            sum[k] += c[k] as u32;
        }
    }
    let n = top.len() as u32;
    [(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8]
}

/// « [Raid] [Narniac] : Bonjour à tous » -> (« [Raid] [Narniac] : », « Bonjour à tous ») : ce qui
/// précède le message (canal, nom) reste tel quel, seul le message est traduit. Sans deux-points :
/// toute la ligne est le message.
pub fn split_line(text: &str) -> (String, String) {
    let t = text.trim();
    // Deux-points après un crochet fermant (nom du joueur), ou après le premier mot (« Thrall
    // dit : »).
    let cut = t
        .char_indices()
        .filter(|&(_, c)| c == ':' || c == '：')
        .map(|(i, c)| i + c.len_utf8())
        .find(|&i| {
            let before = &t[..i];
            before.contains(']') || before.split_whitespace().count() <= 4
        });
    match cut {
        Some(i) if i < t.len() => (t[..i].trim_end().to_string(), t[i..].trim().to_string()),
        _ => (String::new(), t.to_string()),
    }
}

/// Lecture retenue parmi celles des différents moteurs (latin, cyrillique...) : celle dont la
/// langue est reconnue avec le plus d'assurance (un moteur latin lit du russe en lettres
/// latines sans sens), puis la plus longue en lettres ; la première à égalité. Une lecture faite
/// surtout de signes est écartée.
pub fn best_reading(readings: &[String]) -> Option<String> {
    let letters = |t: &str| {
        let l = t.chars().filter(|c| c.is_alphabetic()).count();
        let total = t.chars().filter(|c| !c.is_whitespace()).count().max(1);
        if l * 2 < total {
            0
        } else {
            l
        }
    };
    let sure = |t: &str| match crate::lang::detect(t) {
        crate::lang::Detected::Lang(_, c) => (c * 100.0).round() as i64,
        _ => 0,
    };
    readings
        .iter()
        .enumerate()
        .map(|(i, t)| (i, t.trim()))
        .filter(|(_, t)| letters(t) >= 2)
        .max_by_key(|(i, t)| (sure(t), letters(t), std::cmp::Reverse(*i)))
        .map(|(_, t)| t.to_string())
}

/// Une ligne lue : texte reconnu, couleur, et traduction affichée une fois prête.
#[derive(Clone, Debug)]
pub struct Reading {
    pub prefix: String,
    pub message: String,
    pub color: [u8; 3],
    /// « [EN] … » une fois traduite ; `None` : en cours, ou rien à traduire.
    pub shown: Option<String>,
    /// Rien à traduire (langue du client, ou illisible).
    pub settled: bool,
    pub at: Instant,
}

/// Lectures et traductions en cours d'une partie.
#[derive(Default)]
pub struct Reader {
    /// Lectures par empreinte de ligne.
    known: HashMap<u64, Reading>,
    /// Empreintes envoyées à la reconnaissance, pas encore revenues, et couleur de leur texte.
    reading: HashMap<u64, [u8; 3]>,
    /// Dernière capture de chaque place (fenêtre, ligne), pour ne pas relire plus d'une fois par
    /// `REREAD`.
    last: HashMap<(u8, usize), (u64, Instant)>,
    /// Empreintes dont la traduction est demandée.
    asked: HashSet<u64>,
    /// Ordre d'arrivée des empreintes (les plus anciennes oubliées au-delà de `KEEP`).
    order: VecDeque<u64>,
}

/// Une même place n'est pas recapturée plus souvent.
pub const REREAD: Duration = Duration::from_millis(100);
/// Lectures gardées (une ligne revue après avoir défilé n'est pas relue).
const KEEP: usize = 400;

impl Reader {
    pub fn new() -> Reader {
        Reader::default()
    }

    /// Faut-il capturer cette place maintenant ?
    pub fn due(&self, frame: u8, li: usize, now: Instant) -> bool {
        self.last.get(&(frame, li)).is_none_or(|(_, t)| now.saturating_duration_since(*t) >= REREAD)
    }

    /// Une capture d'une place : renvoie l'empreinte à envoyer à la reconnaissance si elle est
    /// nouvelle (ni connue, ni en cours).
    pub fn captured(&mut self, frame: u8, li: usize, img: &Image, now: Instant) -> Option<u64> {
        if !has_ink(img) {
            self.last.insert((frame, li), (0, now));
            return None;
        }
        let sig = signature(img);
        self.last.insert((frame, li), (sig, now));
        if self.known.contains_key(&sig) || self.reading.contains_key(&sig) {
            return None;
        }
        self.reading.insert(sig, ink_color(img));
        Some(sig)
    }

    /// Lecture revenue de la reconnaissance. `foreign` : langue du message si elle n'est pas
    /// celle du client (sinon rien à traduire). Renvoie (empreinte, message, langue) à traduire.
    pub fn read(&mut self, sig: u64, text: Option<String>, foreign: &dyn Fn(&str) -> Option<&'static str>, now: Instant) -> Option<(String, &'static str)> {
        let color = self.reading.remove(&sig).unwrap_or([255, 255, 255]);
        let text = text.unwrap_or_default();
        let (prefix, message) = split_line(&text);
        let lang = if message.chars().filter(|c| c.is_alphabetic()).count() >= 2 { foreign(&message) } else { None };
        // Même texte déjà traduit sous une autre empreinte (fond différent derrière la ligne) :
        // traduction reprise.
        let reuse = self.known.values().find(|r| r.message == message && r.prefix == prefix && r.shown.is_some()).and_then(|r| r.shown.clone());
        let settled = lang.is_none() && reuse.is_none();
        self.known.insert(sig, Reading { prefix, message: message.clone(), color, shown: reuse.clone(), settled, at: now });
        self.order.push_back(sig);
        while self.order.len() > KEEP {
            if let Some(old) = self.order.pop_front() {
                self.known.remove(&old);
            }
        }
        match (lang, reuse) {
            (Some(l), None) => Some((message, l)),
            _ => None,
        }
    }

    /// Demande de traduction partie pour cette empreinte.
    pub fn asked(&mut self, sig: u64) {
        self.asked.insert(sig);
    }

    /// Traduction revenue (`shown` : « [EN] … » ; `None` : échec, rien à poser).
    pub fn done(&mut self, sig: u64, shown: Option<String>) {
        self.asked.remove(&sig);
        if let Some(r) = self.known.get_mut(&sig) {
            match shown {
                Some(s) => r.shown = Some(s),
                None => r.settled = true,
            }
        }
    }

    /// Texte à poser sur la place (fenêtre, ligne) d'après sa dernière capture : préfixe et
    /// traduction, et la couleur du texte.
    pub fn overlay(&self, frame: u8, li: usize) -> Option<(String, [u8; 3])> {
        let (sig, _) = self.last.get(&(frame, li))?;
        let r = self.known.get(sig)?;
        let shown = r.shown.as_ref()?;
        let text = if r.prefix.is_empty() { shown.clone() } else { format!("{} {shown}", r.prefix) };
        Some((text, r.color))
    }

    /// Traduction déjà faite d'un message lu à l'écran, retrouvé par son texte (lettres et
    /// chiffres seulement, sans casse : les petites erreurs de ponctuation de la lecture ne
    /// comptent pas).
    pub fn translation_for(&self, message: &str) -> Option<String> {
        let key = norm(message);
        if key.chars().count() < 3 {
            return None;
        }
        self.known.values().find(|r| r.shown.is_some() && norm(&r.message) == key).and_then(|r| r.shown.clone())
    }

    /// Places qui n'existent plus (la fenêtre a changé) : oubliées.
    pub fn retain_places(&mut self, alive: &dyn Fn(u8, usize) -> bool) {
        self.last.retain(|(f, li), _| alive(*f, *li));
    }

    pub fn pending(&self) -> usize {
        self.reading.len() + self.asked.len()
    }
}

fn norm(t: &str) -> String {
    t.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ligne d'essai : fond sombre, « encre » claire dessinée par `ink` (colonnes allumées).
    fn line(w: usize, h: usize, ink: &dyn Fn(usize, usize) -> bool, level: u8) -> Image {
        let mut bgra = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                let (b, g, r) = if ink(x, y) { (level / 2, level, level) } else { (20, 18, 16) };
                bgra[i] = b;
                bgra[i + 1] = g;
                bgra[i + 2] = r;
                bgra[i + 3] = 255;
            }
        }
        Image { w, h, bgra }
    }

    #[test]
    fn signature_survives_fading_and_changes_with_the_text() {
        let a = |x: usize, y: usize| (x / 3) % 2 == 0 && (4..12).contains(&y);
        let b = |x: usize, y: usize| (x / 5) % 2 == 0 && (4..12).contains(&y);
        let bright = line(80, 16, &a, 250);
        let faded = line(80, 16, &a, 160);
        assert!(has_ink(&bright) && has_ink(&faded));
        assert_eq!(signature(&bright), signature(&faded), "effacement doux : même ligne");
        assert_ne!(signature(&bright), signature(&line(80, 16, &b, 250)));
        // Effacée : plus rien à lire.
        assert!(!has_ink(&line(80, 16, &a, 60)));
        // Couleur du texte : celle de l'encre (jaune clair ici).
        let c = ink_color(&bright);
        assert!(c[0] > 200 && c[1] > 200 && c[2] < 150, "{c:?}");
        // Agrandie 2 fois : quatre fois plus de pixels, encre au même endroit.
        let up = bright.upscale(2);
        assert_eq!((up.w, up.h), (160, 32));
        assert!(up.lum(1, 10) > 200 && up.lum(7, 10) < 60);
    }

    #[test]
    fn channel_and_name_stay_only_the_message_is_translated() {
        assert_eq!(split_line("[Raid] [Narniac] : Bonjour à tous"), ("[Raid] [Narniac] :".into(), "Bonjour à tous".into()));
        assert_eq!(split_line("[Raid Leader] [Hans]: pull in 10, stack on me"), ("[Raid Leader] [Hans]:".into(), "pull in 10, stack on me".into()));
        assert_eq!(split_line("Thrall dit : Pour la Horde !"), ("Thrall dit :".into(), "Pour la Horde !".into()));
        // Deux-points dans le message, loin du début, sans nom : toute la ligne.
        assert_eq!(split_line("ok so the plan is: tank left and heal right always"), ("".into(), "ok so the plan is: tank left and heal right always".into()));
        assert_eq!(split_line("[2. Commerce] [Olga]: WTS mats: cheap"), ("[2. Commerce] [Olga]:".into(), "WTS mats: cheap".into()));
    }

    #[test]
    fn the_reading_with_the_most_letters_wins() {
        // Un moteur latin lit « Все на месте » en lettres latines : la lecture cyrillique l'emporte.
        assert_eq!(best_reading(&["Bce Ha Mecte, rotobbI".into(), "Все на месте, готовы".into()]).as_deref(), Some("Все на месте, готовы"));
        assert_eq!(best_reading(&["|||: ;;".into(), "Hallo zusammen".into()]).as_deref(), Some("Hallo zusammen"));
        assert_eq!(best_reading(&["".into(), " ".into()]), None);
    }

    #[test]
    fn a_line_is_read_once_translated_once_and_shown_where_it_now_is() {
        let t0 = Instant::now();
        let mut r = Reader::new();
        let ink = |x: usize, y: usize| (x / 3) % 2 == 0 && (4..12).contains(&y);
        let img = line(90, 16, &ink, 240);
        assert!(r.due(1, 0, t0));
        let sig = r.captured(1, 0, &img, t0).expect("nouvelle ligne : à lire");
        assert!(!r.due(1, 0, t0 + Duration::from_millis(50)));
        // Recapturée pendant la lecture : pas relue.
        assert!(r.captured(1, 0, &img, t0 + Duration::from_millis(120)).is_none());
        let en = |m: &str| if m.contains("stack") { Some("en") } else { None };
        let ask = r.read(sig, Some("[Raid] [Hans]: stack on me".into()), &en, t0);
        assert_eq!(ask, Some(("stack on me".into(), "en")));
        r.asked(sig);
        assert_eq!(r.pending(), 1);
        assert!(r.overlay(1, 0).is_none(), "pas de plaque avant la traduction");
        r.done(sig, Some("[EN] groupez-vous sur moi".into()));
        let (text, color) = r.overlay(1, 0).unwrap();
        assert_eq!(text, "[Raid] [Hans]: [EN] groupez-vous sur moi");
        assert!(color[0] > 200 && color[2] < 150, "couleur de l'encre capturée : {color:?}");
        // Une nouvelle ligne arrive : celle-ci monte d'une place ; recapturée là, même empreinte :
        // rien à relire, la plaque suit.
        assert!(r.captured(1, 1, &img, t0 + Duration::from_millis(300)).is_none());
        assert!(r.overlay(1, 1).is_some());
        // Ligne dans la langue du client : lue, rien à traduire, pas de plaque.
        let other = line(90, 16, &|x, y| (x / 4) % 2 == 0 && (4..12).contains(&y), 240);
        let s2 = r.captured(1, 0, &other, t0 + Duration::from_millis(300)).unwrap();
        assert!(r.read(s2, Some("[Raid] [Paul] : on y va".into()), &en, t0).is_none());
        assert!(r.overlay(1, 0).is_none());
        // Même texte revu sur un autre fond (autre empreinte) : traduction reprise sans demande.
        let third = line(90, 16, &|x, y| (x / 6) % 2 == 0 && (3..13).contains(&y), 240);
        let s3 = r.captured(1, 2, &third, t0 + Duration::from_millis(400)).unwrap();
        assert!(r.read(s3, Some("[Raid] [Hans]: stack on me".into()), &en, t0).is_none());
        assert!(r.overlay(1, 2).is_some());
        assert_eq!(r.pending(), 0);
        // Fin du combat : le vrai texte arrive (ponctuation différente) ; la traduction lue à
        // l'écran sert en attendant la sienne.
        assert_eq!(r.translation_for("Stack on me!").as_deref(), Some("[EN] groupez-vous sur moi"));
        assert!(r.translation_for("stack on him").is_none());
    }
}
