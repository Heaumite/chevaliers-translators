# Étude : modèles de traduction sous licence Apache 2.0

Demande : un équivalent de Gemma sous licence Apache, aussi bon ou meilleur, ou plus petit.
Critères, dans l'ordre : le moins de mémoire vidéo, le débit (pack low 1 à 4 messages par
seconde, moyen 1 à 4 toutes les 2 s, high 1 à 4 toutes les 3 s), la meilleure qualité. Règle de
Brice : ne changer que si les conditions sont meilleures.

Candidats : Gemma 4 (Google, avril 2026, première génération Gemma sous Apache 2.0 ; E2B, E4B,
12B, 26B A4B, 31B) et Index-Translate (bilibili, sur Qwen3.5, Apache 2.0, 2B / 9B / 35B-A3B, 150
langues). Même banc que le pack low (7 directions, 224 segments, COMET-22), llama.cpp b12211 ;
vitesse : 40 messages de chat, processeur 2 fils, seul sur la machine.

| Modèle | Licence | COMET | COMET chat | COMET actualités | chrF++ | s/msg (CPU) | Mémoire vidéo estimée |
| --- | --- | --- | --- | --- | --- | --- | --- |
| MiLMMT-46 1B (pack low) | Gemma | 81,61 | 79,88 | 84,51 | 54,1 | 1,87 | ~0,7 Go |
| Gemma 4 E2B (Q4_0) | Apache 2.0 | 82,93 | 83,05 | 82,74 | 57,6 | 1,59 | ~1,5 Go (+1,3 Go de mémoire vive) |
| Index-Translate-2B (IQ4_XS) | Apache 2.0 | 82,55 | 82,23 | 83,08 | 56,5 | 3,37 | ~1,2 Go |
| MiLMMT-46 4B (pack moyen) | Gemma | 83,86 | 83,37 | 84,68 | 57,6 | 4,41 | ~2,0 Go |
| Gemma 4 E4B (Q4_0) | Apache 2.0 | 84,84 | 85,41 | 83,88 | 60,5 | 3,17 | ~3,0 Go (+1,6 Go de mémoire vive) |

Mémoire vidéo : fichier moins les plongements par couche (per_layer_token_embd, 1,32 Go pour E2B,
1,59 Go pour E4B), que llama.cpp garde en mémoire vive (couche d'entrée) ; à confirmer en jeu.

Écarts par tirage (intervalle à 95 %) :
- Gemma 4 E2B contre MiLMMT 1B : +1,32 [+0,19 ; +2,46] ; chat +3,17 [+1,61 ; +4,80] ; actualités −1,77 [−2,94 ; −0,73] ;
- Gemma 4 E4B contre MiLMMT 4B : +0,98 [+0,06 ; +1,86] ; chat +2,05 [+0,81 ; +3,31] ; actualités −0,79 [−1,88 ; +0,28] ;
- Gemma 4 E2B contre MiLMMT 4B : −0,92 [−1,85 ; −0,02] ; chat −0,32 [−1,65 ; +0,93].

Chat par direction (COMET) : Gemma 4 E2B devant MiLMMT 1B partout (de→fr 82,8/77,7 ; es→fr
83,2/78,1 ; pl→fr 83,3/79,6 ; ru→fr 78,1/74,9) ; Gemma 4 E4B devant MiLMMT 4B partout sauf fr→ru
(fr→de 87,1/81,7 ; es→fr 85,7/83,2 ; ru→fr 82,3/79,9). Index-Translate-2B : faible vers le polonais
(pl→fr chat 76,3) et deux fois plus lent sur processeur (attention linéaire de Qwen3.5).

Décision (0.18.0, 08/12/2026 après-midi) : à la demande de Brice, les catégories low, medium et
high ont chacune **deux modèles**, un rapide et un de qualité, et la traduction bascule de l'un à
l'autre selon le lot de messages :

| Catégorie | Rapide | Qualité |
| --- | --- | --- |
| low | MiLMMT-46 1B | Gemma 4 E2B |
| medium | MiLMMT-46 4B | Gemma 4 E4B |
| high | Index-Translate-9B (pas mesuré ici) | MiLMMT-46 12B (pas mesuré ici) |

Les Gemma 4 entrent donc comme modèles « qualité » (meilleurs sur le chat, plus de mémoire vidéo),
sans remplacer les MiLMMT-46. Pistes : élagage du vocabulaire de Gemma 4 et IQ4_XS avec matrice
d'importance (comme le pack Europe) ; fichier MTP de Gemma 4 (60 Mo) comme brouillon ; mesure en
jeu des deux modèles high.
