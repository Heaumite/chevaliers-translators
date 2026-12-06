Modèles de traduction des packs de Chevaliers Translators, téléchargés par l'application. Il n'y a rien à installer à la main.

- pack Europe (0.17.1 et suivantes) : MiLMMT-46 4B v1.0 (Xiaomi, entraîné à partir de Gemma 3), quantifié en IQ4_XS avec une matrice d'importance calculée sur des traductions entre les langues du projet ;
- pack low (0.17.8 et suivantes) : MiLMMT-46 1B v1.0, quantifié en Q4_K_M ; modèle de base de tous les joueurs, et brouillon du pack Europe (décodage spéculatif) ;
- vocabulaire des deux limité aux écritures latine, grecque et cyrillique : le découpage d'un texte européen ne change pas ;
- construits par GitHub Actions avec `outils/pack_europe.py` (workflow « Pack Europe ») ; l'empreinte SHA-256 de chaque fichier est dans son fichier `.sha256`.

Gemma is provided under and subject to the Gemma Terms of Use found at ai.google.dev/gemma/terms (voir NOTICE.txt).
