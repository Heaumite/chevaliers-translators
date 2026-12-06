//! Langue du royaume d'un joueur (0.17.7).
//!
//! L'identifiant de chaque joueur (GUID, « Player-1335-0A1B2C3D ») porte le numéro de son royaume
//! d'origine ; l'addon le joint à chaque message. Un royaume français, allemand, espagnol, italien
//! ou russe dit la langue probable de ses joueurs : elle départage les messages incertains (voir
//! `lang::Speakers`). Les royaumes anglais d'Europe sont internationaux : pas d'indice.
//!
//! Données : `data/royaumes.tsv`, tirées de LibRealmInfo (licence zlib, `data/NOTICE-royaumes.txt`).

use std::collections::HashMap;
use std::sync::OnceLock;

const DATA: &str = include_str!("../data/royaumes.tsv");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Realm {
    pub name: &'static str,
    /// Langue du royaume (frFR, deDE, enUS...).
    pub locale: &'static str,
    /// EU ou US.
    pub region: &'static str,
}

fn table() -> &'static HashMap<u32, Realm> {
    static T: OnceLock<HashMap<u32, Realm>> = OnceLock::new();
    T.get_or_init(|| {
        DATA.lines()
            .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
            .filter_map(|l| {
                let f: Vec<&'static str> = l.split('\t').collect();
                let id = f.first()?.parse().ok()?;
                Some((id, Realm { name: f.get(1)?, locale: f.get(2)?, region: f.get(3)? }))
            })
            .collect()
    })
}

/// Royaume d'après son numéro.
pub fn by_id(id: u32) -> Option<Realm> {
    table().get(&id).copied()
}

/// Langue des joueurs d'un royaume, quand elle en dit quelque chose : pas pour les royaumes
/// anglophones (internationaux en Europe), ni pour un royaume inconnu.
pub fn language(id: u32) -> Option<&'static str> {
    let r = by_id(id)?;
    if r.locale.starts_with("en") {
        return None;
    }
    crate::lang::from_locale(r.locale)
}

/// Numéro du royaume dans un GUID de joueur (« Player-1335-0A1B2C3D »).
pub fn id_of_guid(guid: &str) -> Option<u32> {
    let mut it = guid.split('-');
    (it.next()? == "Player").then_some(())?;
    it.next()?.parse().ok()
}

/// Expéditeur reçu de l'addon : « Nom-Royaume\x1Enuméro » (0.17.7) ; nom et numéro du royaume.
pub fn split_sender(raw: &str) -> (&str, Option<u32>) {
    match raw.split_once('\u{1E}') {
        Some((name, id)) => (name, id.trim().parse().ok()),
        None => (raw, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn realms_give_their_players_language() {
        assert_eq!(by_id(1335).map(|r| (r.name, r.locale, r.region)), Some(("Ysondre", "frFR", "EU")));
        assert_eq!(language(1335), Some("fr"));
        assert_eq!(language(580), Some("de")); // Blackmoore
        assert_eq!(language(1604), Some("ru")); // Свежеватель Душ
        // Royaumes anglophones (internationaux) et inconnus : aucun indice.
        assert_eq!(language(1301), None); // Outland
        assert_eq!(language(999_999), None);
        assert_eq!(id_of_guid("Player-1335-0A1B2C3D"), Some(1335));
        assert_eq!(id_of_guid("Creature-0-1-2"), None);
        assert_eq!(split_sender("Hans-Blackmoore\u{1E}580"), ("Hans-Blackmoore", Some(580)));
        assert_eq!(split_sender("Hans-Blackmoore"), ("Hans-Blackmoore", None));
        assert!(table().len() > 500);
    }
}
