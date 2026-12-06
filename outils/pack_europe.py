"""Packs de Chevaliers Translators : MiLMMT-46 (Xiaomi, conditions Gemma), vocabulaire élagué aux
langues européennes.

- pack Europe (0.17.1) : MiLMMT-46 4B, quantifié en IQ4_XS avec une matrice d'importance calculée
  sur des traductions entre les 22 langues européennes, l'ukrainien et le serbe ;
- pack low (0.17.8) : MiLMMT-46 1B, quantifié en Q4_K_M. Même liste de jetons que le pack Europe :
  il lui sert aussi de brouillon (décodage spéculatif).

Étapes (toutes reproductibles, mêmes octets à chaque fois) :
  1. le Q8_0 publié sur Hugging Face, à une révision fixée (empreinte SHA-256 vérifiée) ;
  2. vocabulaire élagué (outils/elaguer_vocab.py) : jetons des écritures latine, grecque et
     cyrillique, de la ponctuation et des émojis ; un texte européen se découpe exactement comme
     avant ;
  3. llama-quantize (llama.cpp b12211) ;
  4. empreinte du résultat comparée à outils/packs/<pack>.sha256.

La matrice d'importance est passée par son nom seul, depuis outils/packs/ : llama-quantize recopie
ce chemin dans le fichier produit, qui reste ainsi le même octet pour octet sur tout PC.

python outils/pack_europe.py <dossier de travail> <dossier des binaires llama.cpp> [europe|low] [--sans-source]
  --sans-source : supprime le Q8_0 téléchargé une fois élagué (place disque de GitHub Actions).
"""
import hashlib, os, subprocess, sys, urllib.request

ROOT = os.path.dirname(os.path.abspath(__file__))
WORK, BIN = sys.argv[1], sys.argv[2]
PACK = next((a for a in sys.argv[3:] if a in ("europe", "low")), "europe")
PACKS = os.path.join(ROOT, "packs")

SPECS = {
    "europe": {
        "src_url": "https://huggingface.co/mradermacher/MiLMMT-46-4B-v1.0-GGUF/resolve/3d05b58ace3d89a89af0574cdc49c84567f33969/MiLMMT-46-4B-v1.0.Q8_0.gguf",
        "src_sha": "92796e263e22461c273c9f964ba4c1454d8dc764a482af60bc1ad9c269d9e7d0",
        "src": "MiLMMT-46-4B-v1.0.Q8_0.gguf",
        "pruned": "MiLMMT-46-4B-v1.0-europe.Q8_0.gguf",
        # Fichier élagué de référence (22/11/2026, gguf 0.19.0) : 3 906 988 096 octets.
        "pruned_sha": "0cef9dfd7de93062815dbe3849dce65662cddf2a6403414749c99a0e6f34ddce",
        "out": "MiLMMT-46-4B-v1.0-europe.IQ4_XS.gguf",
        "quantize": ["--imatrix", "milmmt-46-4b-europe.imatrix.gguf", "--token-embedding-type", "q4_k"],
        "type": "IQ4_XS",
    },
    "low": {
        "src_url": "https://huggingface.co/mradermacher/MiLMMT-46-1B-v1.0-GGUF/resolve/34df5efbe6592773ec168cc7b307728c08623472/MiLMMT-46-1B-v1.0.Q8_0.gguf",
        "src_sha": "e813418992ee1eae0d2859ca1a610b31ad19577078803aed4124dc9518f84b22",
        "src": "MiLMMT-46-1B-v1.0.Q8_0.gguf",
        "pruned": "MiLMMT-46-1B-v1.0-europe.Q8_0.gguf",
        # Fichier élagué de référence (06/12/2026, gguf 0.19.0) : 967 600 864 octets.
        "pruned_sha": "6890131560d4b134fa65966ed88c7127622c9c37580746a696b68a68c469ace9",
        "out": "MiLMMT-46-1B-v1.0-europe.Q4_K_M.gguf",
        "quantize": [],
        "type": "Q4_K_M",
    },
}
S = SPECS[PACK]


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for b in iter(lambda: f.read(1 << 22), b""):
            h.update(b)
    return h.hexdigest()


os.makedirs(WORK, exist_ok=True)
src = os.path.join(WORK, S["src"])
if not os.path.exists(src) or sha256(src) != S["src_sha"]:
    print("téléchargement :", S["src_url"], flush=True)
    urllib.request.urlretrieve(S["src_url"], src)
assert sha256(src) == S["src_sha"], "fichier source inattendu"
pruned = os.path.abspath(os.path.join(WORK, S["pruned"]))
subprocess.run([sys.executable, os.path.join(ROOT, "elaguer_vocab.py"), src, pruned], check=True)
pruned_sha = sha256(pruned)
print("élagué :", os.path.getsize(pruned), "octets, SHA-256", pruned_sha,
      "(conforme)" if pruned_sha == S["pruned_sha"] else f"(DIFFÉRENT de la référence {S['pruned_sha']})", flush=True)
if "--sans-source" in sys.argv:
    os.remove(src)
out = os.path.abspath(os.path.join(WORK, S["out"]))
subprocess.run([os.path.abspath(os.path.join(BIN, "llama-quantize")), "--allow-requantize", *S["quantize"], pruned, out, S["type"]],
               check=True, cwd=PACKS)
if "--sans-source" in sys.argv:
    os.remove(pruned)
digest, size = sha256(out), os.path.getsize(out)
print(f"{S['out']} : {size} octets, SHA-256 {digest}")
want = os.path.join(PACKS, f"{PACK}.sha256")
if os.path.exists(want):
    expected = open(want).read().split()[0]
    assert digest == expected, f"empreinte {digest}, attendue {expected}"
    print("empreinte conforme")
