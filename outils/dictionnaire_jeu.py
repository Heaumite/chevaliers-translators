"""Noms du jeu dans chaque langue du client (0.17.8) : zones, lieux, donjons, raids, boss et
créatures du journal, factions, PNJ, classes, spécialisations, races.

Tirés des tables du client de WoW (UiMap, JournalInstance, JournalEncounter), exportées en CSV
par https://wago.tools pour chaque langue du jeu. Écrit `app/data/noms_jeu.tsv`, relu par
l'application à côté de `termes.tsv` (qui garde la priorité : abréviations, corrections).

    python3 outils/dictionnaire_jeu.py [dossier de cache]
"""
import csv, io, os, re, subprocess, sys

LOCALES = [("en", "enUS"), ("fr", "frFR"), ("de", "deDE"), ("es", "esES"), ("it", "itIT"), ("ru", "ruRU"), ("pt", "ptBR")]
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "app", "data", "noms_jeu.tsv")
csv.field_size_limit(10**8)


def table(name, loc, cache):
    path = os.path.join(cache, f"{name}-{loc}.csv")
    if not os.path.exists(path):
        url = f"https://wago.tools/db2/{name}/csv?locale={loc}"
        # Téléchargé par curl (présent sous Windows 10 et suivants, et sous Linux).
        subprocess.run(["curl", "-sSfL", "-m", "180", "-o", path, url], check=True)
    return list(csv.DictReader(io.StringIO(open(path, encoding="utf-8").read())))


def clean(s):
    s = (s or "").strip()
    s = re.sub(r"\|c[0-9a-fA-F]{8}|\|r", "", s)
    return s


# Noms qui ne sont pas des noms propres du jeu, ou trop courants pour être reconnus sans risque.
SKIP = re.compile(r"^(test|unused|zzold|old |\[|placeholder|dnt|deprecated)|\b(test|unused|DNT|PH|Placeholder)\b", re.I)


def proper_single(names):
    """Nom d'un seul mot gardé seulement s'il est un nom propre : identique en anglais et dans au
    moins 3 des langues latines du jeu (« Thrall »). Un mot courant est traduit (« Mist » -> « Brume »)."""
    en = names.get("en", "")
    same = sum(1 for l in ("fr", "de", "es", "it") if names.get(l) == en)
    return same >= 3


def main():
    cache = sys.argv[1] if len(sys.argv) > 1 else os.path.join(ROOT, "outils", "cache-wago")
    os.makedirs(cache, exist_ok=True)
    rows = {}  # clé -> {lang: nom}
    kinds = {}  # clé -> genre (ordre de priorité ci-dessous)
    lower = set()  # clés écrites en minuscules (classes, sauf en allemand)

    def put(kind, key, lang, name):
        rows.setdefault((kind, key), {})[lang] = clean(name)
        kinds[(kind, key)] = kind

    for lang, loc in LOCALES:
        for r in table("UiMap", loc, cache):
            if r.get("Type") in ("2", "3"):
                put("zone", r["ID"], lang, r["Name_lang"])
        for r in table("JournalInstance", loc, cache):
            put("instance", r["ID"], lang, r["Name_lang"])
        for r in table("JournalEncounter", loc, cache):
            put("boss", r["ID"], lang, r["Name_lang"])
        # 0.17.8 : créatures des rencontres, factions, lieux (sous-zones, villes), PNJ, classes,
        # spécialisations à plusieurs mots et races.
        for r in table("JournalEncounterCreature", loc, cache):
            put("adds", r["ID"], lang, r["Name_lang"])
        for r in table("Faction", loc, cache):
            put("faction", r["ID"], lang, r["Name_lang"])
        for r in table("AreaTable", loc, cache):
            put("lieu", r["ID"], lang, r["AreaName_lang"])
        for r in table("Creature", loc, cache):
            put("pnj", r["ID"], lang, r["Name_lang"])
        for r in table("ChrClasses", loc, cache):
            key = r.get("Filename") or r["Name_lang"]
            put("classe", key, lang, r["Name_lang"])
            lower.add(("classe", key))
        for r in table("ChrSpecialization", loc, cache):
            put("spe", r["ID"], lang, r["Name_lang"])
        for r in table("ChrRaces", loc, cache):
            put("race", r["ID"], lang, r["Name_lang"])
    order = ["zone", "instance", "boss", "adds", "faction", "lieu", "pnj", "classe", "spe", "race"]
    seen = set()
    out = []
    count = {k: 0 for k in order}
    for key in sorted(rows, key=lambda k: (order.index(k[0]), int(k[1]) if str(k[1]).isdigit() else 0, str(k[1]))):
        names = rows[key]
        kind = key[0]
        en = names.get("en", "")
        if len(en) < 4 or SKIP.search(en) or en.lower() in seen:
            continue
        if re.search(r"[0-9()\[\]<>_]|\bDNT\b|^Summoned |Bunny|Trigger|Credit|Dummy|Invisible|Placeholder", en):
            continue
        if re.search(r"test|delete|sub ?zone|client scene|scene |copy of|zzz|unused|deprecated|\bnyi\b", en, re.I):
            continue
        # « The Tank », « The Pit » : article et mot courant ; laissés au modèle (lieux et PNJ).
        if kind in ("lieu", "pnj") and re.fullmatch(r"(The|A|An) \S+", en):
            continue
        single = " " not in en
        if single and kind in ("adds", "faction", "lieu", "pnj") and not proper_single(names):
            continue
        # Spécialisations d'un seul mot (« Feu », « Protection ») : mots courants, laissés au modèle.
        if kind == "spe" and single:
            continue
        seen.add(en.lower())
        count[kind] += 1
        cells = []
        for lang, _ in LOCALES:
            n = names.get(lang, "").replace("\t", " ").replace("|", "/")
            if key in lower and lang != "de":
                n = n.lower()
            # Même nom qu'en anglais : case vide pour une autre langue (le nom anglais reste).
            cells.append(n if lang == "en" or (n and n != en) else "")
        # Nom d'un seul mot : reconnu seulement écrit avec sa majuscule (« =Bastion », pas
        # « bastion ») ; sauf les classes, écrites en minuscules dans le chat (« druid »).
        if key not in lower:
            cells = ["=" + c if c and " " not in c and "'" not in c else c for c in cells]
        out.append("\t".join(cells))
    with open(OUT, "w", encoding="utf-8", newline="\n") as f:
        f.write("# Noms du jeu par langue du client (zones, lieux, donjons, raids, boss et créatures du journal,\n")
        f.write("# factions, PNJ, classes, spécialisations, races), tirés des tables du client de World of\n")
        f.write("# Warcraft (exportées par wago.tools). Généré par outils/dictionnaire_jeu.py : ne pas modifier\n")
        f.write("# à la main, corriger dans termes.tsv (prioritaire). Noms © Blizzard Entertainment.\n")
        f.write("[noms]\n")
        f.write("\t".join(l for l, _ in LOCALES) + "\n")
        f.write("\n".join(out) + "\n")
    print(f"{len(out)} noms -> {OUT} : " + ", ".join(f"{k} {v}" for k, v in count.items()))


if __name__ == "__main__":
    main()
