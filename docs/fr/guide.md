# Guide de poolgate

Ce guide s’adresse à la personne qui installe un serveur poolgate pour elle-même, puis y branche ses propres ordinateurs. Il suit le parcours dans l’ordre : installer le serveur, ajouter les comptes, configurer les ordinateurs, régler la répartition, protéger le serveur, l’entretenir et comprendre les messages. Chaque partie renvoie à la page de référence en anglais qui donne le détail complet.

Le programme `poolgate` affiche ses messages en anglais. Ce guide les cite tels quels et les explique en français.

L’interface web existe en anglais et en français. Elle s’affiche en français quand le navigateur préfère le français ; sinon, choisissez « Français » dans son sélecteur de langue, et le navigateur retient ce choix. Ce guide cite les libellés de l’interface française, suivis du libellé anglais entre parenthèses la première fois.

Dans les exemples, le serveur a l’adresse `192.168.1.10` sur le réseau local. Le port 8080 sert les ordinateurs, le port 8081 l’interface web. `<clé>` tient la place d’une clé d’appareil. Remplacez ces valeurs par les vôtres.

> [!IMPORTANT]
> Trois choses à savoir avant de compter sur poolgate :
>
> - **Ce n’est pas un produit officiel.** poolgate n’est ni affilié à Anthropic ou à OpenAI,
>   ni approuvé, ni pris en charge par eux. Les noms de leurs produits ne figurent ici que pour
>   dire avec quoi la passerelle fonctionne.
> - **Rien ne garantit que cet usage reste accepté.** Un abonnement est prévu pour le client de
>   son fournisseur. Les points d’accès auxquels poolgate transmet les requêtes ne sont pas des
>   API publiques prévues pour une passerelle tierce. Un fournisseur peut les changer ou refuser
>   cet usage à tout moment, et c’est le titulaire du compte qui en porte le risque.
> - **Il est fait pour un seul propriétaire.** poolgate sert les comptes d’une personne à ses
>   propres ordinateurs. Partager un abonnement entre plusieurs personnes sort des conditions de
>   l’abonnement.

## Sommaire

1. [Ce que fait poolgate, et ce qu’il ne fait pas](#1-ce-que-fait-poolgate-et-ce-quil-ne-fait-pas)
2. [Installer le serveur](#2-installer-le-serveur)
3. [L’interface web et le jeton d’administration](#3-linterface-web-et-le-jeton-dadministration)
4. [Ajouter des comptes](#4-ajouter-des-comptes)
5. [Pools, routes et clés d’appareil](#5-pools-routes-et-clés-dappareil)
6. [Configurer un ordinateur](#6-configurer-un-ordinateur)
7. [Répartition des sessions et quotas](#7-répartition-des-sessions-et-quotas)
8. [Comptes payants (clé API)](#8-comptes-payants-clé-api)
9. [Référence courte](#9-référence-courte)
10. [Sécurité](#10-sécurité)
11. [Entretenir le serveur](#11-entretenir-le-serveur)
12. [Messages et leur sens](#12-messages-et-leur-sens)
13. [Pages de référence en anglais](#13-pages-de-référence-en-anglais)

---

## 1. Ce que fait poolgate, et ce qu’il ne fait pas

poolgate est une passerelle auto-hébergée pour Claude Code et le Codex CLI. Vous la faites tourner sur une machine à vous, vous y connectez une fois vos abonnements, et chacun de vos ordinateurs reçoit une clé d’appareil. Cette clé fait partie de l’adresse qu’utilise l’ordinateur : `http://192.168.1.10:8080/d/<clé>`.

Pour chaque requête, poolgate :

1. reconnaît la clé et la route de pools qu’elle peut utiliser ;
2. choisit un compte dans ces pools ;
3. remplace l’identifiant de connexion de la requête, ainsi que l’identifiant du compte qu’elle nomme, par ceux de ce compte (section [10.12](#1012-ce-que-poolgate-change-dans-une-requête)) ;
4. transmet la requête au fournisseur du compte, renvoie la réponse en continu et écrit une ligne dans l’historique.

Trois types de comptes peuvent être mis en commun :

| Type | Sert | Payé |
|---|---|---|
| Abonnement Claude (Pro ou Max) | Claude Code | par l’abonnement |
| Abonnement ChatGPT | le Codex CLI | par l’abonnement |
| Clé API (OpenRouter, ou un autre fournisseur qui parle l’API Messages d’Anthropic) | Claude Code, en secours ou pour des modèles routés, seulement pour les clés d’appareil qui l’autorisent | au jeton |

Ce que poolgate ne fait pas :

- **Pas de TLS.** Le serveur parle HTTP en clair. Hors d’un réseau de confiance, il lui faut un VPN ou un proxy inverse TLS devant lui (section [10](#10-sécurité)).
- **Pas de traduction entre formats.** Une requête de Claude Code va à un abonnement Claude ou à une clé API ; une requête du Codex CLI va à un abonnement ChatGPT, jamais à un compte payant. poolgate n’est pas une API générale pour d’autres outils.
- **Pas de comptes d’utilisateurs.** Un seul jeton d’administration donne tous les droits.
- **Aucune ruse envers les clients.** Claude Code et le Codex CLI vont vers poolgate parce que leurs propres réglages le disent, comme ils iraient vers n’importe quelle autre adresse de base. Aucun programme n’est modifié, et aucune manipulation de DNS ou de certificat ne fait passer la passerelle pour le service du fournisseur.
- **Aucune lecture des connexions des clients.** poolgate ne lit jamais les fichiers de connexion de Claude Code ni du Codex CLI : les comptes sont connectés sur le serveur, une seule fois.
- **Aucune requête de son propre chef pour garder un cache ou une session « au chaud ».** Ses seuls appels à lui sont les connexions, les renouvellements de jetons, les lectures de quota et de dépense, la lecture du coût des requêtes payantes et, seulement quand vous lancez `poolgate update`, la demande de la dernière version à GitHub et son téléchargement. Ils s’identifient comme `poolgate/<version>`.
- **Aucune garantie sur les modèles tiers.** Avec une clé OpenRouter, poolgate transmet la requête de Claude Code telle quelle, à part la correspondance de modèle et les champs retirés que vous configurez. Un modèle qui n’est pas d’Anthropic peut échouer sur les appels d’outils dont Claude Code dépend : essayez-le sur une tâche courte avant de compter dessus.

---

## 2. Installer le serveur

Il vous faut :

- **une machine qui reste allumée** : petit serveur, NAS, mini-PC ou ordinateur de bureau. Elle a Docker Engine avec le plugin Compose, ou elle fait tourner directement le programme `poolgate` (Linux, macOS ou Windows) ;
- **un abonnement Claude** (Pro ou Max), **un abonnement ChatGPT**, ou les deux ;
- **un ordinateur** avec Claude Code ou le Codex CLI, sur le même réseau que le serveur.

poolgate est un seul programme. `poolgate serve` fait tourner le serveur ; les commandes pour les ordinateurs (`setup`, `claude`, `codex`, `run`, `doctor`, `login`) sont dans le même programme. Le serveur ouvre deux ports :

| Port par défaut | Nom | Rôle |
|---|---|---|
| 8080 | l’écoute des appareils (device listener) | les ordinateurs, aux adresses `/d/<clé>/…` |
| 8081 | l’écoute d’administration (admin listener) | l’interface web et l’API d’administration |

Cette partie installe poolgate pour un réseau local où vous faites confiance à chaque machine. Pour le joindre d’ailleurs, lisez d’abord la section [10](#10-sécurité).

### 2.1 Avec Docker

Sur le serveur, dans un dossier vide :

```sh
mkdir poolgate && cd poolgate
curl -fsSLO https://github.com/Djomobil/poolgate/releases/latest/download/docker-compose.yml
curl -fsSL -o .env https://github.com/Djomobil/poolgate/releases/latest/download/env.example
```

Ouvrez `.env` dans un éditeur et changez les deux lignes qui donnent l’adresse du serveur :

```sh
POOLGATE_BIND=192.168.1.10
POOLGATE_PUBLIC_URL=http://192.168.1.10:8080
```

`POOLGATE_BIND` est l’adresse de la machine sur laquelle les deux ports sont publiés. `POOLGATE_PUBLIC_URL` est le début de l’adresse donnée à chaque ordinateur : une adresse que les ordinateurs peuvent joindre. Les autres lignes de `.env` sont facultatives et expliquées dans le fichier lui-même, et dans [deploy/README.md](../../deploy/README.md#configuration) (en anglais).

Démarrez :

```sh
docker compose up -d
```

Le conteneur fait tourner l’image `ghcr.io/djomobil/poolgate` avec un utilisateur sans privilèges, sur un système de fichiers en lecture seule, et garde la base dans un volume Docker.

Obtenez ensuite le jeton d’administration, qui ouvre l’interface web :

```sh
docker compose exec poolgate /usr/local/bin/poolgate admin-token
```

La commande affiche un jeton, une seule fois. Rangez-le dans un gestionnaire de mots de passe. Un conteneur n’a pas de terminal pour montrer le premier jeton : le premier démarrage l’a donc écrit dans le fichier `admin-token.txt` du volume de données. Cette commande le remplace et supprime ce fichier.

Passez à la section [3](#3-linterface-web-et-le-jeton-dadministration).

### 2.2 Avec le programme seul

Installez `poolgate` sur le serveur. Sous Linux et macOS :

```sh
curl -fsSL https://github.com/Djomobil/poolgate/releases/latest/download/install.sh | sh
```

Sous Windows, dans PowerShell :

```powershell
irm https://github.com/Djomobil/poolgate/releases/latest/download/install.ps1 | iex
```

Le script vérifie le téléchargement avec sa somme SHA-256 publiée, puis installe le programme pour l’utilisateur courant, sans droits d’administrateur : dans `~/.local/bin`, ou dans `%LOCALAPPDATA%\Programs\poolgate` sous Windows. Ouvrez un nouveau terminal ensuite. Les archives de chaque système sont aussi sur la [page des versions](https://github.com/Djomobil/poolgate/releases).

Démarrez le serveur sur l’adresse du réseau local :

```sh
poolgate serve --listen 192.168.1.10:8080 --admin-listen 192.168.1.10:8081 --data-dir ~/poolgate-data
```

Dans un terminal, le premier démarrage affiche le jeton d’administration une seule fois, sur la ligne `admin token`. Copiez-le dans un gestionnaire de mots de passe : il ne sera plus affiché, et `poolgate admin-token` en émet un nouveau s’il est perdu. Le démarrage affiche aussi un avertissement, `WARNING: the device listener on … is reachable from other machines …`, parce que les écoutes sont joignables par d’autres machines en HTTP clair. Sur un réseau local, c’est attendu.

Sans option, `poolgate serve` n’écoute que sur `127.0.0.1`, qu’aucune autre machine ne peut joindre, et garde ses données dans `./data`.

**L’adresse publique.** Le début de l’adresse donnée aux ordinateurs vient de `--public-url`, sinon de l’adresse d’écoute. Si le serveur écoute sur toutes ses adresses (`--listen 0.0.0.0:8080`), donnez toujours `--public-url http://192.168.1.10:8080` : sinon les ordinateurs recevraient une adresse en `0.0.0.0`, qu’ils ne peuvent pas joindre. Une fois enregistrée dans l’interface web (page « Réglages » (Settings), champ « Adresse publique » (Public URL)), l’adresse publique l’emporte sur `--public-url` à chaque démarrage.

### 2.3 Le faire tourner comme service (Linux, systemd)

Donnez-lui d’abord un utilisateur et un dossier de données à lui :

```sh
sudo useradd --system --no-create-home poolgate
sudo mkdir -p /srv/poolgate/data
sudo chown poolgate: /srv/poolgate/data
```

Copiez le programme là où cet utilisateur peut le lancer :

```sh
sudo install -m 755 ~/.local/bin/poolgate /usr/local/bin/poolgate
```

Puis créez `/etc/systemd/system/poolgate.service` :

```ini
[Unit]
Description=poolgate
After=network-online.target
Wants=network-online.target

[Service]
User=poolgate
ExecStart=/usr/local/bin/poolgate serve --listen 192.168.1.10:8080 --admin-listen 192.168.1.10:8081 --data-dir /srv/poolgate/data
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

Et lancez-le :

```sh
sudo systemctl enable --now poolgate
```

Un service n’a pas de terminal : au premier démarrage, le jeton d’administration est écrit dans `admin-token.txt`, dans le dossier de données, lisible par son seul propriétaire. Copiez-le, puis supprimez le fichier. Vous pouvez aussi émettre tout de suite un nouveau jeton :

```sh
sudo -u poolgate poolgate admin-token --data-dir /srv/poolgate/data
```

`systemctl stop poolgate` laisse les requêtes en cours se terminer, pendant 30 secondes au plus.

Toutes les options de `poolgate serve`, avec leur variable d’environnement, sont dans la section [9.2](#92-options-de-poolgate-serve).

---

## 3. L’interface web et le jeton d’administration

Dans un navigateur, ouvrez `http://192.168.1.10:8081/`. Collez le jeton dans le champ « Jeton d’administration » (Admin token), puis cliquez sur « Se connecter » (Sign in). L’interface garde le jeton dans cet onglet seulement (le `sessionStorage` du navigateur) : il disparaît à la fermeture de l’onglet. Le jeton n’est jamais mis dans un cookie.

L’interface a sept pages :

| Page | Ce qu’elle montre |
|---|---|
| « Vue d’ensemble » (Overview) | les comptes et leurs quotas, les sessions en cours et la raison de leur placement, l’activité des dernières 24 heures |
| « Comptes » (Accounts) | les comptes, leur état et leurs quotas |
| « Clés » (Keys) | les clés d’appareil, leurs limites et les demandes de clé |
| « Usage » (Usage) | la consommation par clé, propriétaire, compte, modèle, pool ou fournisseur |
| « Requêtes » (Requests) | l’historique des requêtes, la plus récente en premier |
| « Pools » (Pools) | chaque pool, ses comptes et les clés qui l’utilisent |
| « Réglages » (Settings) | les réglages du serveur |

Commencez par « Réglages » : vérifiez l’« Adresse publique ». Elle doit être une adresse que chaque ordinateur peut joindre, ici `http://192.168.1.10:8080`. C’est le début de l’adresse que recevra chaque ordinateur.

**Jeton perdu ou divulgué.** `poolgate admin-token` émet un nouveau jeton et l’affiche ; l’ancien cesse aussitôt de fonctionner. Le serveur peut continuer à tourner. Avec Docker :

```sh
docker compose exec poolgate /usr/local/bin/poolgate admin-token
```

Avec le programme, sur le serveur, avec le même dossier de données que le serveur et sous l’utilisateur qui le fait tourner :

```sh
poolgate admin-token --data-dir /srv/poolgate/data
```

Il n’existe qu’un jeton à la fois. Trop de jetons erronés depuis une même adresse la bloquent un moment (section [10.6](#106-échecs-dauthentification-et-blocage)).

---

## 4. Ajouter des comptes

Les identifiants de chaque compte sont gardés chiffrés sous la clé maîtresse du serveur et ne sont plus jamais affichés.

### 4.1 Un abonnement, depuis l’interface web

1. Page « Comptes », cliquez sur « Ajouter un compte » (Add account), puis choisissez « Claude (abonnement) » (Claude (subscription)) ou « ChatGPT / Codex (abonnement) » (ChatGPT / Codex (subscription)).
2. Choisissez les « Pools du nouveau compte » (Pools for the new account) ; par défaut, le pool `default`.
3. Cliquez sur « Ouvrir la page d’autorisation » (Open authorization page). Elle s’ouvre dans un nouvel onglet : connectez-vous avec le compte à mettre en commun.
4. Revenez à l’interface et collez ce qu’affiche la dernière page :
   - pour Claude, le code affiché à la fin de la connexion ;
   - pour ChatGPT, l’adresse complète de la page `http://localhost:1455/…` où le navigateur s’arrête. Cette page ne s’affiche pas, et c’est normal : copiez son adresse depuis la barre d’adresse.

Quand le navigateur tourne sur le serveur lui-même, poolgate reçoit directement la réponse et il n’y a rien à coller. Une connexion commencée dans l’interface reste valable 15 minutes.

Le compte apparaît ensuite comme « Disponible » (Available). Ses jauges de quota affichent « pas encore mesuré » (not measured yet) jusqu’à ce qu’une requête ou une lecture les remplisse. Un compte est lu une fois à son ajout.

### 4.2 Un abonnement, depuis un autre ordinateur avec `poolgate login`

`poolgate login` fait la même chose depuis n’importe quel ordinateur qui a `poolgate` et un navigateur, sans rien à coller. Il ouvre la page de connexion du fournisseur, attend le retour du navigateur pendant 10 minutes au plus, puis affiche `Signed in: account "<nom>" (<id>).`

Pour un compte Claude :

```sh
poolgate login --server http://192.168.1.10:8081 --token-file ~/poolgate-admin-token.txt
```

Pour un compte ChatGPT :

```sh
poolgate login --server http://192.168.1.10:8081 --token-file ~/poolgate-admin-token.txt --provider codex
```

| Option | Rôle |
|---|---|
| `--server` | l’adresse de l’**interface web** (port 8081), pas celle des appareils ; obligatoire |
| `--token-file` | le fichier qui contient le jeton d’administration, seul. Sans cette option, le jeton est lu dans la variable `POOLGATE_ADMIN_TOKEN` |
| `--provider` | `anthropic` (par défaut) pour un abonnement Claude, `codex` pour un abonnement ChatGPT |
| `--pool` | le pool du compte s’il est créé ; à répéter pour plusieurs. Par défaut, `default` |
| `--account` | l’id d’un compte existant à reconnecter |
| `--no-browser` | affiche l’adresse de connexion sans ouvrir de navigateur |
| `--insecure-http` | accepte une adresse `http://` vers une machine qui n’est ni celle-ci ni sur un réseau privé |

Un fichier vaut mieux que la variable : un jeton tapé dans une commande reste dans l’historique du shell.

Pour un compte ChatGPT, le navigateur revient sur `http://localhost:1455/…` : le port 1455 doit être libre sur cet ordinateur. Fermez d’abord tout `codex login` en cours.

Le jeton d’administration voyage avec la requête. Une adresse `http://` est donc refusée si sa machine n’est ni celle-ci ni sur un réseau privé (plages des réseaux domestiques et des VPN maillés, noms en `.lan`, `.local`, `.internal`, la liste complète est dans [configuration.md](../configuration.md#poolgate-login)). `--insecure-http` lève ce refus ; ne l’utilisez que si tout le réseau sur le chemin est le vôtre.

### 4.3 Se reconnecter

Quand une connexion expire ou est révoquée, le compte passe en « Connexion requise » (Sign-in required). Cliquez sur « Se reconnecter » (Sign in again) sur sa ligne, ou lancez `poolgate login --account <id>`, et connectez-vous avec le **même** compte. Ses nouveaux identifiants remplacent les anciens et il sert de nouveau. Si le navigateur est connecté à un autre compte, rien n’est remplacé sur le compte visé : changez de compte dans le navigateur et recommencez.

### 4.4 Nom, priorité, pools, activation

« Modifier » (Edit) sur la ligne d’un compte change :

- son **nom**, affiché dans l’interface et l’historique ;
- sa « Priorité » (Priority) : un nombre entier, `0` par défaut, le plus petit est préféré (section [5.1](#51-pools-et-routes)) ;
- ses **pools**.

Un compte désactivé ne sert plus rien et garde sa connexion. Supprimer un compte efface ses identifiants ; ses sessions passent à un autre compte, et l’historique garde ses requêtes passées.

Pour ajouter une clé API payante, voir la section [8](#8-comptes-payants-clé-api).

---

## 5. Pools, routes et clés d’appareil

### 5.1 Pools et routes

Un **pool** est un groupe de comptes nommé. Un compte appartient à un pool ou plusieurs. Un pool existe dès qu’un compte porte son nom, et tout nouveau compte va dans le pool `default` sauf si vous en choisissez d’autres. Il n’y a pas de bouton pour créer un pool : donnez un nouveau nom de pool à un compte, avec « Pools… » (Pools…) sur la page « Pools », ou « Modifier » sur la page « Comptes ». Un nom de pool compte 1 à 32 caractères parmi les minuscules sans accent, les chiffres, `-` et `_`.

Une **route** est la liste ordonnée des pools qu’une clé d’appareil peut utiliser ; par défaut `["default"]`. Changez-la page « Clés », avec le bouton de modification de la colonne « Route », ou avec « Route… » (Route…) à côté de la clé, page « Pools ».

Pour chaque nouvelle session, poolgate parcourt la route de la clé dans l’ordre (sauf quand la requête nomme un pool : section [5.4](#54-un-pool-pour-un-lancement)) :

1. Dans le premier pool qui a un compte du bon type **sous le seuil de bascule** (section [7.1](#71-sessions-seuil-de-bascule-et-cache)), il choisit un de ces comptes. Parmi eux, seuls ceux qui ont le plus petit numéro de priorité prennent les nouvelles sessions ; le mode de répartition (section [7.2](#72-les-modes-de-répartition)) départage les autres.
2. Quand tous les comptes de tous les pools de la route ont passé le seuil, il prend le moins chargé de ceux qui restent utilisables : c’est le « Dernier recours » (Last resort).
3. Quand aucun n’est utilisable, la requête échoue avec une erreur 429 qui dit quand le premier compte revient.

Un pool suivant de la route sert donc dès qu’aucun compte des pools précédents n’est sous le seuil, et pas seulement quand ils sont tous hors service.

Quelques usages :

- **Un seul pool pour tout.** Tous les comptes dans `default`, toutes les clés routées vers `["default"]`. C’est le plus simple, et le bon choix dans la plupart des cas.
- **Une réserve.** Mettez un compte de rechange dans un pool `reserve`, et donnez aux clés la route `["default", "reserve"]` : la réserve ne prend des sessions que quand tous les comptes de `default` ont passé le seuil.
- **Garder un ordinateur sur certains comptes.** Mettez les comptes qu’il peut utiliser dans un pool `work`, et routez sa clé vers `["work"]` seulement.
- **Garder un compte pour plus tard dans un pool.** Donnez-lui un numéro de priorité plus grand que les autres : il ne prend de nouvelles sessions que quand les autres ont passé le seuil.
- **Garder une session sur un compte.** Mettez un compte dédié seul dans un pool `redteam`, ajoutez `redteam` à la route de la clé, et lancez cette session avec `poolgate --pool redteam claude` (section [5.4](#54-un-pool-pour-un-lancement)).

### 5.2 Clés d’appareil

Créez une clé par ordinateur : vous voyez ce que chacun consomme, et vous pouvez en couper un sans toucher aux autres. Une clé se crée à la main (ci-dessous) ou par une demande de l’ordinateur (section [5.3](#53-demandes-de-clé)).

Page « Clés », « Créer une clé » (Create key) :

- « Nom de l’appareil » (Device name), par exemple « Portable bureau » ;
- « Propriétaire » (Owner), facultatif : une simple étiquette qui regroupe l’usage sur la page « Usage ». Elle ne crée aucun utilisateur ;
- « Route » (Route) : les pools essayés, dans l’ordre ;
- « Autoriser les comptes payants » (Allow paid accounts), désactivé par défaut, et « Plafond quotidien de la clé » (Key daily cap), facultatif : voir la section [8](#8-comptes-payants-clé-api) ;
- « Limites » (Limits), facultatives : voir la section [10.7](#107-limites-par-clé-dappareil).

À la création, une fenêtre affiche **une seule fois** l’adresse de l’ordinateur, `http://192.168.1.10:8080/d/<clé>`, avec trois blocs à copier : « 1. Commande recommandée » (1. Recommended command), la commande `poolgate setup --url "…"` ; « 2. Claude Code, à la main » (2. Claude Code, by hand), la variable pour PowerShell et pour un shell POSIX ; « 3. Codex CLI », l’extrait de `config.toml`. Copiez-les tout de suite : le secret n’est plus jamais affiché.

« Renouveler le secret » (Rotate secret) donne une nouvelle adresse ; l’ancien secret cesse aussitôt de fonctionner, et l’ordinateur doit recevoir la nouvelle adresse. Désactiver ou supprimer une clé coupe l’ordinateur ; l’historique d’usage est conservé.

### 5.3 Demandes de clé

Au lieu de créer la clé vous-même, vous pouvez laisser l’ordinateur la demander avec `poolgate setup --server` (section [6.2](#62-première-façon-lordinateur-demande-sa-clé)), puis l’approuver d’un clic. Aucune clé n’est jamais donnée sans votre approbation.

Le réglage « Demandes de clé depuis les ordinateurs » (Key requests from computers), page « Réglages », décide quand un ordinateur peut demander :

| Valeur | Effet |
|---|---|
| « Quand je les ouvre » (When I open them), par défaut | Seulement pendant les minutes qui suivent un clic sur « Ajouter un ordinateur » (Add a computer), page « Clés ». La durée se choisit à côté du bouton : 5, 10, 15, 30 ou 60 minutes, 10 par défaut. « Fermer maintenant » (Close now) referme plus tôt, et chaque redémarrage du serveur referme aussi |
| « Toujours » (Always) | Toute machine qui joint l’écoute des appareils peut demander à tout moment. À réserver à un serveur sur un réseau de confiance |
| « Désactivées » (Off) | Aucune demande : vous créez chaque clé à la main |

Quand une demande arrive, la carte « Demandes d’appareil » (Key requests) apparaît au-dessus de la liste des clés, page « Clés », et le menu affiche le nombre de demandes en attente. Chaque ligne montre le nom proposé (par défaut le nom de l’ordinateur), un code de la forme `K7QD-3MXA` en gros caractères, depuis quand la demande existe et quand elle expire, et l’adresse d’où elle vient (« depuis » suivi de l’adresse) quand le serveur la connaît. Derrière un proxy inverse qui n’est pas déclaré de confiance, c’est l’adresse du proxy.

**Comparez le code.** L’ordinateur qui a fait la demande affiche le même code. Vérifiez qu’ils sont identiques avant d’approuver : toute machine qui joint le serveur pendant que les demandes sont ouvertes peut en déposer une, et le code est ce qui prouve que la demande affichée est celle de l’ordinateur que vous avez devant vous. Si le code ne correspond pas, ou si vous ne reconnaissez pas la demande, refusez-la.

- « Approuver » (Approve) ouvre le formulaire de création de clé, avec le nom proposé et le code rappelé au-dessus. Vous pouvez y changer le nom, le propriétaire, la route et les limites. « Approuver et créer la clé » (Approve and create key) crée la clé : l’ordinateur la reçoit directement, et aucune fenêtre ne vous montre le secret.
- « Refuser » (Deny) demande confirmation et ne crée aucune clé. L’ordinateur apprend le refus et peut refaire une demande.

Une demande vit 10 minutes, approuvée ou non. Au plus 8 demandes attendent à la fois sur le serveur, dont 3 au plus depuis une même adresse. Une demande approuvée affiche « Approuvée, en attente de l’ordinateur » (Approved, waiting for the computer) jusqu’à ce que l’ordinateur récupère sa clé ; il dispose d’au moins une minute pour cela, et ne la reçoit qu’une fois.

Les demandes ne vivent qu’en mémoire. Une clé approuvée mais jamais récupérée (ordinateur éteint, `poolgate setup` interrompu) est supprimée quand la demande expire, et à l’arrêt normal du serveur. Après un arrêt brutal (plantage, coupure de courant), une telle clé peut rester dans la liste sans que personne n’en ait le secret : supprimez-la à la main.

Les recettes de [deploy/README.md](../../deploy/README.md) pour internet ne publient jamais les demandes de clé : pour un ordinateur éloigné, créez la clé à la main et envoyez-lui la commande `poolgate setup --url "…"` par un canal de confiance.

### 5.4 Un pool pour un lancement

Il arrive qu’une session doive tourner sur les comptes d’un seul pool, et sur aucun autre compte : par exemple un pool `redteam` qui contient un compte dédié à ce travail. Choisissez le pool au lancement du client, avec `--pool` placé avant la commande :

```sh
poolgate --pool redteam claude
poolgate --pool redteam codex
poolgate --pool redteam run -- <commande> [arguments]
```

La variable `POOLGATE_POOL` donne le pool quand `--pool` est absent. Le déroulement du lancement est décrit à la section [6.6](#66-lancer-les-clients).

Le pool doit faire partie de la route de la clé de l’ordinateur. Avant de lancer le client, le lanceur demande au serveur s’il en fait partie (sauf quand `POOLGATE_URL` donne l’adresse) : un pool absent de la route arrête le lancement, tout comme un nom mal orthographié. Sans cette vérification, le serveur refuse chaque requête du lancement avec une erreur 403. Ajoutez le pool à la route page « Clés », avec le bouton de modification de la colonne « Route » de la clé. Cette vérification ne regarde que la route : un pool de la route sans aucun compte connecté la passe, et la première requête échoue alors avec `poolgate: no signed-in Claude account in pools [redteam]`.

Chaque requête de ce lancement est ensuite servie comme si la route de la clé ne contenait que ce pool :

- Seuls les comptes qui portent ce pool la servent. Aucun autre compte n’est jamais essayé, même quand tous les comptes du pool sont à court de quota, déconnectés ou refusés par leur fournisseur.
- Les étapes de la section [5.1](#51-pools-et-routes) s’appliquent à l’intérieur du pool : un compte sous le seuil de bascule d’abord, puis le « Dernier recours », puis une erreur 429 qui dit quand le premier compte du pool revient.
- Les erreurs ne nomment que ce pool, par exemple `poolgate: every account of pools [redteam] is out of quota`.
- Chaque ligne de l’historique des requêtes nomme le pool qui a servi la requête, comme pour toute requête.

Une session sur un compte qui porte aussi le pool choisi peut y rester, selon les règles habituelles de la section [7.1](#71-sessions-seuil-de-bascule-et-cache). Une session qui était sur un compte hors du pool passe sur un compte du pool dès sa première requête avec `--pool`. Ce passage compte comme un changement de compte, et la conversation repart avec un nouveau cache sur ce compte (section [7.1](#71-sessions-seuil-de-bascule-et-cache)).

La route contient toujours le pool : les sessions ordinaires de la clé peuvent donc aussi atteindre ses comptes, comme n’importe quel pool de la route. Pour réserver un compte à ces lancements :

- mettez-le dans son propre pool seulement, pas aussi dans un pool que les sessions ordinaires de la clé utilisent en premier ;
- placez ce pool en dernier dans la route de la clé. Les sessions ordinaires ne l’atteignent alors que quand tous les comptes des pools précédents ont passé le seuil de bascule.

Le serveur doit faire tourner poolgate 0.3.0 ou une version plus récente. Un serveur plus ancien répond `poolgate: no such route` à la vérification du lanceur, et le lanceur dit qu’il faut mettre le serveur à jour.

---

## 6. Configurer un ordinateur

Le programme `poolgate` installé sur chaque ordinateur est le même que celui du serveur. Sur un ordinateur, ses commandes dirigent Claude Code et le Codex CLI vers le serveur, les lancent à travers lui, vérifient l’installation et la défont. Elles n’ont jamais besoin du jeton d’administration. Elles n’affichent jamais l’adresse complète d’une clé : elles la montrent coupée après quatre caractères, `http://192.168.1.10:8080/d/0123…`.

### 6.1 Installer le programme

Sous Linux et macOS :

```sh
curl -fsSL https://github.com/Djomobil/poolgate/releases/latest/download/install.sh | sh
```

Sous Windows, dans PowerShell :

```powershell
irm https://github.com/Djomobil/poolgate/releases/latest/download/install.ps1 | iex
```

Plus tard, `poolgate update` met le programme à jour ; relancer le script le fait aussi. Ouvrez ensuite un nouveau terminal, pour que le `PATH` soit à jour.

Installez Claude Code, le Codex CLI ou les deux comme leurs fournisseurs l’expliquent. poolgate ne les installe pas, ne modifie pas leurs programmes et n’a pas besoin qu’ils soient connectés.

### 6.2 Première façon, l’ordinateur demande sa clé

C’est la façon la plus simple quand l’ordinateur joint directement l’écoute des appareils du serveur : sur le réseau local, ou par un VPN maillé.

1. Dans l’interface web, page « Clés », cliquez sur « Ajouter un ordinateur » (sauf si le réglage des demandes de clé vaut « Toujours »).
2. Sur l’ordinateur, lancez :

   ```sh
   poolgate setup --server http://192.168.1.10:8080
   ```

   L’adresse est celle des **appareils** (port 8080), pas celle de l’interface web. Sans `http://`, `http://` est supposé.
3. La commande affiche un code et attend :

   ```text
   Asking http://192.168.1.10:8080 for a key named "work-laptop" ...
   Approve this computer in the poolgate web UI: page "Keys", under "Key requests".
   The code shown there must be:  K7QD-3MXA
   Waiting for the approval (10 minutes at most, Ctrl+C to give up) ...
   ```

   Dans l’interface en français, `"Keys"` est la page « Clés » et `"Key requests"` la carte « Demandes d’appareil ». Vérifiez que le code y est le même, puis cliquez sur « Approuver ».
4. L’ordinateur reçoit sa clé (`Approved: key "work-laptop".`) et l’enregistre aussitôt dans son fichier client (`Saved the key in poolgate's client file <fichier>.`).
5. `setup` demande ensuite ce que `poolgate claude` et `poolgate codex` doivent faire quand aucun serveur ne répond (`If no server answers [stop]: `). Entrée garde `stop` (section [6.8](#68-quand-aucun-serveur-ne-répond)).
6. Il affiche, fichier par fichier, ce qu’il va changer, puis demande `Apply these changes? [y/N]`. Répondez `y`.

La clé porte le nom de l’ordinateur, sauf si vous donnez `--name work-laptop`. Si la demande est refusée, expire ou échoue avant l’arrivée de la clé, rien n’est écrit.

Le serveur ne remet la clé qu’au programme qui l’a demandée : la demande porte l’empreinte d’un secret qui ne quitte jamais l’ordinateur, et la clé n’est remise que contre ce secret.

Si vous répondez non à `Apply these changes?`, ou s’il n’y a pas de terminal et pas de `--yes`, les fichiers de Claude Code et du Codex CLI restent intacts, mais la clé reste dans le fichier client : `poolgate claude` et `poolgate codex` s’en servent, et `poolgate setup --undo` la retire.

La clé approuvée existe sur le serveur sous le nom que vous avez validé. `poolgate setup --undo` ne la supprime pas : si l’ordinateur n’en a plus besoin, désactivez-la ou supprimez-la page « Clés ».

### 6.3 Deuxième façon, l’adresse d’une clé

Cette façon marche partout, y compris derrière un proxy inverse sur internet, où les demandes de clé ne sont jamais publiées.

1. Dans l’interface web, page « Clés », cliquez sur « Créer une clé ». Donnez-lui un nom et, si besoin, une route et des limites.
2. L’interface affiche une commande, une seule fois, prête à copier :

   ```sh
   poolgate setup --url "http://192.168.1.10:8080/d/<clé>"
   ```

3. Lancez-la sur l’ordinateur.

Qui détient cette commande détient la clé. Si vous l’envoyez à un autre ordinateur, utilisez un canal de confiance, puis effacez le message.

### 6.4 Les questions et les options de `setup`

Dans un terminal, `setup` vérifie d’abord que le serveur connaît la clé (`GET <adresse>/d/<clé>/api/hello`, 5 secondes au plus), puis montre ce qu’il va changer et demande confirmation. Sans terminal, ajoutez `--yes`.

Sans `--url` ni `--server`, `setup` prend l’adresse dans `POOLGATE_URL`, sinon dans son fichier client. S’il n’en trouve aucune et qu’il y a un terminal, il pose des questions. La première est `Server address or device URL [http://127.0.0.1:8080]: `. Collez l’adresse complète d’une clé, ou seulement l’adresse du serveur ; dans ce cas, il demande ensuite `Device key, the part after /d/ (leave empty to ask the server for one): `, et une réponse vide envoie une demande de clé, comme `--server`. Une réponse inutilisable est expliquée en une ligne, `This answer cannot be used: <reason>.`, qui ne répète jamais ce que vous avez tapé, puis la question est reposée, trois fois au plus.

Options utiles :

| Option | Rôle |
|---|---|
| `--url <URL>` | l’adresse de la clé, `http://<serveur>:8080/d/<clé>` |
| `--server <ADRESSE>` | l’adresse des appareils du serveur : demande une clé, même si une adresse est déjà configurée |
| `--name <NOM>` | le nom proposé pour la clé demandée ; 1 à 64 caractères, sans caractère de contrôle. Par défaut, le nom de l’ordinateur |
| `--client claude` ou `--client codex` | ne configure que ce client ; à répéter pour les deux. Par défaut, tous les clients trouvés dans le `PATH` |
| `--wrapper-only` | n’écrit que le fichier client de poolgate, pour `poolgate claude` et `poolgate codex` |
| `--offline` | ne vérifie pas que le serveur connaît la clé, pour un serveur injoignable maintenant |
| `--yes` | applique sans demander ; obligatoire sans terminal |
| `--dry-run` | affiche ce qui changerait et n’écrit rien |
| `--undo` | remet ce que les `setup` précédents ont changé |
| `--address`, `--add-address`, `--remove-address`, `--list-addresses` | les adresses du serveur (section [6.7](#67-plusieurs-adresses-pour-un-serveur)) |
| `--if-down stop` ou `--if-down direct` | ce que font les lanceurs quand aucun serveur ne répond (section [6.8](#68-quand-aucun-serveur-ne-répond)) |
| `--insecure-http` | accepte une adresse `http://` vers une machine qui n’est ni celle-ci ni sur un réseau privé |

Relancer `setup` avec une nouvelle adresse de clé remplace l’ancienne partout. Les autres adresses enregistrées pour l’ancienne clé ne reçoivent pas la nouvelle : une nouvelle clé (autre identifiant) les retire toutes, en donnant pour chacune le `poolgate setup --add-address <adresse>` qui la rajoute ; une clé renouvelée (même identifiant, nouveau secret) garde celles dont le serveur répond qu’il connaît la nouvelle clé et retire les autres, toutes avec `--offline`. Quand la première adresse ne répond pas, `setup` la laisse telle quelle (`Server: ... (the first address stays as it is)`) et applique quand même `--add-address`, `--remove-address` et `--if-down`.

**L’adresse de l’interface web n’est pas celle des appareils.** Si vous donnez l’adresse de l’interface web (port 8081), `setup` s’arrête sans rien écrire et le dit : `this is the address of the poolgate web UI (the admin listener); devices use the server's device listener, port 8080 by default`.

### 6.5 Ce que `setup` modifie

`setup` écrit trois choses. Avant de modifier pour la première fois un fichier de Claude Code ou du Codex CLI, il en garde une copie à côté, sous le nom `<fichier>.poolgate-bak`.

**Le fichier client de poolgate**, `client.json`, dans `%APPDATA%\poolgate` sous Windows, dans `$XDG_CONFIG_HOME/poolgate` (par défaut `~/.config/poolgate`) ailleurs. La variable `POOLGATE_CLIENT_DIR` désigne un autre dossier. Il contient l’adresse de la clé, les autres adresses du serveur, le choix `--if-down` et la liste de ce que `setup` a changé, pour que `--undo` puisse le remettre. Sous Linux et macOS, il n’est lisible que par vous.

**Les réglages de Claude Code**, `settings.json` dans `~/.claude` (ou dans `CLAUDE_CONFIG_DIR`). `setup` y met `env.ANTHROPIC_BASE_URL` à l’adresse de la clé : Claude Code le lit et envoie ses requêtes à poolgate. Si une variable de proxy est définie (`HTTPS_PROXY`, `HTTP_PROXY` ou `ALL_PROXY`, en majuscules ou minuscules), il ajoute l’hôte du serveur à `env.NO_PROXY`. Il avertit si le même fichier définit `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_USE_BEDROCK` ou `CLAUDE_CODE_USE_VERTEX`, qui feraient contourner poolgate par Claude Code, et n’y touche pas.

**La configuration du Codex CLI**, `config.toml` dans `~/.codex` (ou dans `CODEX_HOME`). `setup` ajoute un fournisseur de modèles nommé `poolgate`, entre deux lignes repères, et le sélectionne dans la partie de premier niveau, avant le premier en-tête de table :

```toml
model_provider = "poolgate"

# >>> poolgate >>>
[model_providers.poolgate]
name = "poolgate"
base_url = "http://192.168.1.10:8080/d/<clé>/backend-api/codex"
wire_api = "responses"
supports_websockets = false
# <<< poolgate <<<
```

Ce fournisseur n’a ni `env_key` ni connexion ChatGPT : l’ordinateur n’a pas besoin de compte ChatGPT, la clé est dans l’adresse. Les réglages du fournisseur choisi auparavant qui ne s’appliquent plus restent dans le fichier, mis en commentaire derrière `# set aside by poolgate setup: `.

C’est tout. `setup` ne lit ni ne copie les fichiers de connexion de Claude Code ou du Codex CLI, ne modifie pas leurs programmes et ne touche ni au DNS, ni aux certificats, ni aux réglages de proxy du système. Un fichier qu’il ne sait pas lire avec certitude n’est jamais écrit : il le dit et renvoie vers `poolgate claude` ou `poolgate codex`.

### 6.6 Lancer les clients

Après `setup`, lancez `claude` et `codex` comme d’habitude. Ils lisent leurs réglages et utilisent la première adresse du serveur.

Les lanceurs de poolgate, `poolgate claude`, `poolgate codex` et `poolgate run -- <commande> [arguments]`, font ce que les commandes simples ne savent pas faire. Par exemple :

```sh
poolgate claude
```

- Ils demandent à toutes les adresses du serveur à la fois si elles connaissent la clé, et lancent le client avec la première qui répond oui (section [6.7](#67-plusieurs-adresses-pour-un-serveur)).
- Ils appliquent le choix fait pour le cas où aucun serveur ne répond (section [6.8](#68-quand-aucun-serveur-ne-répond)).
- Ils marchent même si `setup` n’a pas modifié les fichiers des clients (`--wrapper-only`) : `poolgate claude` définit `ANTHROPIC_BASE_URL` pour Claude Code, et `poolgate codex` passe le fournisseur au Codex CLI par des options `-c`.
- Quand une variable de proxy est définie, ils ajoutent l’hôte du serveur à `NO_PROXY` pour le client.

Chaque argument placé après `claude` ou `codex` passe au client sans modification : `poolgate claude --continue` lance `claude --continue`. Pour cette raison, `poolgate claude --help` affiche l’aide de Claude Code ; `poolgate help claude` affiche celle de poolgate. L’entrée et les sorties standard passent telles quelles, et le code de sortie est celui du programme lancé.

`poolgate run` lance n’importe quelle commande avec deux variables : `ANTHROPIC_BASE_URL` (l’adresse de la clé) et `POOLGATE_CODEX_BASE_URL` (l’adresse de la clé suivie de `/backend-api/codex`), pour des scripts qui appellent le serveur eux-mêmes. Par exemple :

```sh
poolgate run -- claude -p "Résume README.md"
```

Quand le `settings.json` de Claude Code désigne une autre adresse de base, que Claude Code applique par-dessus l’environnement, `poolgate claude` lui passe un fichier de réglages à lui avec `--settings`, pour que l’adresse choisie l’emporte.

La variable `POOLGATE_URL`, quand elle contient l’adresse d’une clé, l’emporte sur le fichier client : les lanceurs utilisent cette adresse seule, sans vérification ni repli.

**Un pool pour un lancement.** Les lanceurs ont une seule option à eux, `--pool`, placée avant la commande : `poolgate --pool redteam claude`, `poolgate --pool redteam codex`, `poolgate --pool redteam run -- <commande>`. `--pool=redteam` marche aussi. Le lancement est alors servi par ce pool de la route de la clé, et par aucun autre compte (section [5.4](#54-un-pool-pour-un-lancement)). Sans `--pool`, la variable `POOLGATE_POOL` donne le pool ; vide, elle compte comme absente. `--pool` l’emporte sur la variable. Sans l’un ni l’autre, rien ne change.

Placé après la commande, `--pool` n’est pas cette option : `poolgate claude --pool x` passe `--pool x` à Claude Code, comme tout autre argument. Devant une autre commande, `--pool` est refusé avec `poolgate: --pool goes with claude, codex and run`, et les autres commandes ne se servent pas de `POOLGATE_POOL`.

Un lancement avec un pool se déroule ainsi :

1. Le nom est vérifié sur l’ordinateur d’abord, avant tout contact avec le serveur. Un nom de pool compte 1 à 32 caractères : `a` à `z`, `0` à `9`, `-` et `_`.
2. Le lanceur choisit l’adresse du serveur comme d’habitude (section [6.7](#67-plusieurs-adresses-pour-un-serveur)).
3. Il demande à cette adresse si la route de la clé contient le pool, `GET <adresse>/d/<clé>/pool/<nom>/api/hello`, en attendant 2 secondes au plus. Il s’arrête si le pool n’est pas dans la route, si la réponse ne nomme pas le pool, ou si le serveur, plus ancien que poolgate 0.3.0, ne sert pas de pool choisi au lancement.
4. Il affiche `poolgate: this launch uses the pool "<name>" only` et lance le client avec le pool dans son adresse de base, `<adresse>/d/<clé>/pool/<nom>` : `poolgate claude` met `ANTHROPIC_BASE_URL` à cette adresse ; `poolgate codex` passe `<adresse>/d/<clé>/pool/<nom>/backend-api/codex` par des options `-c`, puisque `config.toml` contient l’adresse sans le pool ; `poolgate run` met `ANTHROPIC_BASE_URL` à cette adresse et `POOLGATE_CODEX_BASE_URL` à cette adresse suivie de `/backend-api/codex`.

Un lancement avec un pool ne démarre jamais le client avec la connexion propre à l’ordinateur : quand aucun serveur ne répond, il s’arrête, même après `poolgate setup --if-down direct`. Avec `POOLGATE_URL`, le lanceur utilise cette adresse sans rien lui demander, comme d’habitude, et met quand même le pool dans l’adresse de base.

Quand `setup` a mis `env.ANTHROPIC_BASE_URL` dans le `settings.json` de Claude Code, cette adresse n’a pas de pool : `poolgate claude` passe donc son propre fichier de réglages avec `--settings` à chaque lancement avec un pool, et un `--settings` parmi vos propres arguments est alors refusé (section [12.3](#123-dans-les-commandes-de-lordinateur)).

### 6.7 Plusieurs adresses pour un serveur

Un serveur peut être joignable à plusieurs adresses : `http://192.168.1.10:8080` à la maison, `http://100.64.0.5:8080` par un VPN maillé, `https://gateway.example.org` par un proxy inverse. La clé est la même partout. Enregistrez-les toutes :

```sh
poolgate setup --add-address http://100.64.0.5:8080 --add-address https://gateway.example.org
```

Chaque adresse ajoutée est d’abord vérifiée (le serveur doit y connaître la clé), sauf avec `--offline`.

Pour voir les adresses, sans la clé :

```sh
poolgate setup --list-addresses
```

Pour en retirer une (retirer la première fait de la suivante la première) :

```sh
poolgate setup --remove-address http://100.64.0.5:8080
```

Pour remplacer la première, par exemple après un déménagement du serveur :

```sh
poolgate setup --address https://gateway.example.org
```

Comment les lanceurs choisissent :

1. Ils interrogent d’abord les adresses `https://`, toutes en même temps (`GET <adresse>/d/<clé>/api/hello`), en attendant 2 secondes au plus pour chacune.
2. Puis les adresses `http://`, l’une après l’autre, chacune seulement si rien de ce qui a été interrogé avant n’a tranché. Une adresse `http://` transporte la clé en clair : elle ne lui est envoyée que si aucune adresse essayée avant n’a répondu.
3. Dans chaque sorte, l’adresse qui a répondu la dernière fois passe en premier, puis les autres dans leur ordre. `poolgate setup --list-addresses` montre cet ordre.
4. Seule la réponse de poolgate compte. Un autre serveur web à cette adresse, ou la page de connexion d’un réseau d’hôtel ou de café qui répond à toutes les adresses, est ignoré.
5. La première adresse dont le serveur connaît la clé l’emporte. Si ce n’est pas la première de la liste, ils affichent `poolgate: using the poolgate server at <address>`.
6. Si un serveur répond qu’il ne connaît pas la clé, ils s’arrêtent aussitôt : une autre adresse du même serveur dirait la même chose.
7. Si un serveur refuse la clé depuis l’adresse de cet ordinateur (sources autorisées, ou blocage), ils essaient les autres adresses, qui atteignent peut-être le serveur depuis une autre adresse.

`claude` et `codex` lancés directement ne font pas cela : leurs fichiers ne contiennent que la première adresse.

Sur un réseau qui n’est pas le vôtre, une adresse privée en `http://` comme `http://192.168.1.10:8080` peut appartenir à la machine de quelqu’un d’autre, qui voit alors l’adresse de la clé. Un ordinateur qui voyage est plus sûr avec une adresse `https://`, ou une adresse de VPN comme `http://100.64.0.5:8080`, essayée avant l’adresse de la maison : les lanceurs n’interrogent une adresse `http://` que si toutes les `https://` ont échoué, et `poolgate setup --remove-address` retire une adresse de la maison.

### 6.8 Quand aucun serveur ne répond

Quand aucune adresse ne répond, les lanceurs font ce que dit `--if-down` :

- `stop`, le défaut : ils s’arrêtent et listent chaque adresse avec sa réponse. Rien n’atteint le fournisseur.
- `direct` : ils lancent le client sans poolgate, avec la connexion propre à l’ordinateur, et le disent : `poolgate: no poolgate server answered (<addresses>); Claude Code starts on this computer's own sign-in`. Le client parle alors directement à son fournisseur. Il faut pour cela que le client soit connecté sur l’ordinateur lui-même. Un lancement avec un pool ne le fait jamais : il s’arrête (section [6.6](#66-lancer-les-clients)).

Pour lancer le client avec la connexion de l’ordinateur quand aucun serveur ne répond :

```sh
poolgate setup --if-down direct
```

Pour revenir à l’arrêt :

```sh
poolgate setup --if-down stop
```

Les lanceurs ne passent jamais à la connexion de l’ordinateur après qu’un serveur a répondu qu’il ne connaît pas la clé, ou qu’il la refuse depuis cette adresse : une telle réponse est une erreur à corriger, pas une panne.

### 6.9 Vérifier avec `poolgate doctor`

```sh
poolgate doctor
```

La commande ne modifie rien. Elle vérifie :

- d’où vient l’adresse de la clé (le fichier client ou `POOLGATE_URL`) ;
- chaque adresse du serveur, dans l’ordre des lanceurs et aussi loin qu’ils iraient, et celle qu’ils utiliseraient maintenant ; une adresse qu’ils n’atteindraient pas est marquée `not asked` ;
- ce que font les lanceurs quand aucun serveur ne répond ;
- les variables de proxy et `NO_PROXY` ;
- pour Claude Code : s’il est installé, si son `settings.json` désigne poolgate, et si un réglage y contournerait poolgate ;
- pour le Codex CLI : s’il est installé, et si son `config.toml` contient et sélectionne le fournisseur poolgate pour cette adresse.

Chaque ligne commence par `[ok  ]`, `[FAIL]`, `[warn]` ou `[info]`. La dernière ligne est `Every required check passed.` ou `Some required checks failed.` Le code de sortie vaut 0 si toutes les vérifications obligatoires passent, 1 sinon. La présence d’un fichier de connexion d’un client est seulement signalée : poolgate n’en a pas besoin et ne le lit pas. Les avertissements sont expliqués à la section [12.4](#124-avertissements-de-poolgate-doctor).

### 6.10 À la main, sans poolgate sur l’ordinateur

Le programme `poolgate` n’est pas obligatoire sur l’ordinateur : la fenêtre de création de clé donne aussi les réglages à faire à la main.

Pour Claude Code, dans le terminal en cours, en PowerShell :

```powershell
$env:ANTHROPIC_BASE_URL = "http://192.168.1.10:8080/d/<clé>"
claude
```

Dans un shell POSIX :

```sh
export ANTHROPIC_BASE_URL='http://192.168.1.10:8080/d/<clé>'
claude
```

Pour le Codex CLI, ajoutez à `~/.codex/config.toml` l’extrait affiché à la création de la clé, avec la ligne `model_provider = "poolgate"` avant le premier en-tête de table (`[...]`) du fichier :

```toml
model_provider = "poolgate"

[model_providers.poolgate]
name = "poolgate"
base_url = "http://192.168.1.10:8080/d/<clé>/backend-api/codex"
wire_api = "responses"
supports_websockets = false
```

### 6.11 Annuler avec `poolgate setup --undo`

```sh
poolgate setup --undo
```

La commande remet ce que tous les `setup` précédents ont changé :

- un fichier modifié par `setup` et que personne n’a touché depuis reprend exactement son contenu d’avant, depuis sa copie `.poolgate-bak` ;
- un fichier modifié depuis ne perd que ce que `setup` avait ajouté, et garde vos modifications ;
- un fichier que `setup` avait créé est supprimé ;
- les fichiers propres à poolgate (`client.json`, `launch-state.json` et les fichiers `claude-settings-<…>.json` de `poolgate claude`) sont supprimés.

`--dry-run` montre d’abord ce qu’elle ferait. Après `--undo`, `claude` et `codex` utilisent de nouveau leurs propres connexions, et la clé de l’ordinateur existe toujours sur le serveur : désactivez-la ou supprimez-la page « Clés » si l’ordinateur ne doit plus s’en servir.

Référence complète : [clients.md](../clients.md).

---

## 7. Répartition des sessions et quotas

### 7.1 Sessions, seuil de bascule et cache

Claude Code et le Codex CLI envoient un identifiant de session avec chaque requête. poolgate garde chaque session sur le compte qui a servi sa première requête, tant que ce compte reste utilisable et que la session ne reste pas inactive plus longtemps que la « Durée d’affinité des sessions » (Session affinity duration) : 1 heure par défaut, de 1 minute à 7 jours.

Rester sur un compte compte : le fournisseur garde en cache le début de chaque conversation, mais par compte. Une conversation qui change de compte repart de zéro sur le nouveau, et sa requête suivante coûte plus de quota. Ces changements sont comptés : « changements de compte » sur la page « Vue d’ensemble », colonne « Changements de compte » (Account switches) sur la page « Usage ». La colonne « Taux de cache » (Cache hit rate) donne la part de l’entrée lue depuis le cache.

Le « Seuil de bascule » (Switch threshold), 95 % par défaut, de 50 % à 100 %, est la part d’une fenêtre de quota à partir de laquelle un compte ne prend plus de nouvelle session. Une session déjà sur ce compte y reste jusqu’à ce qu’il soit à court de quota ; elle passe alors à un autre compte.

Les fenêtres de quota, telles que les fournisseurs les annoncent, sont une fenêtre de 5 heures et une fenêtre hebdomadaire ; certaines offres ont aussi une fenêtre hebdomadaire propre à un modèle. Chaque fenêtre se compte à part, et une session peut être sur un compte pour une fenêtre et sur un autre pour une autre ; la raison affichée est alors « Rejoint son autre quota » (Joins its other quota).

### 7.2 Les modes de répartition

Le réglage « Répartition des sessions » (Session distribution) décide quel compte d’un pool prend une **nouvelle** session, parmi les comptes sous le seuil qui ont le plus petit numéro de priorité. Il ne déplace pas les sessions qui ont déjà un compte, sauf en mode « Adaptative » (Adaptive).

| Mode (valeur de l’API) | Ce qu’il fait | Quand le choisir |
|---|---|---|
| « Regroupée » (Packed, `off`) | Chaque nouvelle session va sur le compte courant du pool jusqu’à ce qu’il atteigne le seuil ; le suivant devient alors le compte courant | Vous voulez user un compte à la fois et garder les autres intacts |
| « Équilibrée » (Even, `even`), par défaut | Chaque nouvelle session va au compte qui a le moins de sessions actives | Plusieurs conversations à la fois, réparties pour qu’aucun compte ne se remplisse beaucoup plus vite que les autres |
| « Chacun son tour » (Round robin, `round_robin`) | Les nouvelles sessions vont tour à tour sur chaque compte utilisable | Une répartition simple et prévisible |
| « Adaptative » (Adaptive, `adaptive`) | Les nouvelles sessions vont là où du quota hebdomadaire serait sinon perdu le plus tôt ; une session peut changer de compte plus tard | Plusieurs abonnements dont les quotas hebdomadaires repartent à des jours différents, pour qu’aucun ne finisse sa semaine avec du quota inutilisé |

Avec un seul compte par pool, le mode n’a pas d’effet.

### 7.3 Comment décide la répartition adaptative

La page « Réglages » rappelle ces règles sous « Comment décide la répartition adaptative » (How Adaptive decides).

- **Pression.** Pour chaque compte : le quota hebdomadaire qui lui reste sous le seuil, multiplié par la taille de son offre, divisé par le temps jusqu’à sa réinitialisation hebdomadaire (compté entre 1 heure et 7 jours ; 7 jours quand il est inconnu). La pression baisse à mesure que la fenêtre de 5 heures se remplit, jusqu’à 0 au seuil.
- **Placement.** Une nouvelle session va parmi les comptes qui ont au moins 80 % de la plus forte pression : celui qui a eu le moins de sessions dans les 5 dernières minutes la prend, puis celui qui a le moins de requêtes en cours.
- **Marge.** Un compte dont la fenêtre de 5 heures est à moins de 10 points du seuil est laissé de côté tant qu’un autre de même priorité ne l’est pas.
- **Découverte.** Un compte dont la réinitialisation hebdomadaire n’est pas encore connue, et qui n’a pas eu de session dans les 2 dernières minutes, prend la session suivante, pour que son quota soit lu.
- **Déplacements.** Une session ne peut changer de compte qu’après 10 minutes sur le sien, et seulement tant que ce compte est sous le seuil. Les requêtes déjà en cours restent où elles sont. Inactive depuis plus de 5 minutes (son cache a sans doute disparu), elle est replacée quand un autre compte a plus de 1,2 fois sa pression. Encore utilisée, elle change de compte quand la fenêtre de 5 heures du sien arrive à moins de 10 points du seuil et que celle de l’autre non, ou quand un autre compte réinitialise son quota hebdomadaire au moins 6 heures plus tôt avec au moins deux fois la pression.

### 7.4 Pourquoi tel compte a été choisi

Le tableau « Sessions » de la page « Vue d’ensemble » et la page « Requêtes » donnent la raison de chaque placement :

| Raison | Sens |
|---|---|
| « Suit sa session » (Follows its session) | la conversation reste sur le compte où elle était |
| « Compte courant » (Current account) | le compte courant du pool a encore de la marge (« Regroupée »), ou tous les comptes ont passé le seuil et le compte courant reste utilisable |
| « Bascule au seuil » (Switched at threshold) | le compte précédent a atteint le seuil ou a été mis à l’écart |
| « Répartition équilibrée » (Even spread) | placée sur le compte qui a le moins de sessions actives |
| « Chacun son tour » (Round robin) | les comptes utilisables sont pris tour à tour |
| « Pression sur le quota » (Quota pressure) | placée par la répartition adaptative, ou replacée après plus de 5 minutes d’inactivité |
| « Découverte du quota » (Quota discovery) | la réinitialisation hebdomadaire de ce compte n’était pas encore connue |
| « Rejoint son autre quota » (Joins its other quota) | la session n’avait pas encore de compte pour cette fenêtre et rejoint celui de son autre fenêtre |
| « Rééquilibrée » (Rebalanced) | la répartition adaptative a déplacé une session en cours |
| « Dernier recours » (Last resort) | tous les comptes ont passé le seuil ; celui-ci est le moins chargé encore utilisable |
| « Secours payant » (Paid fallback) | aucun abonnement ne pouvait servir : un compte payant a pris la requête |
| « Modèle routé » (Routed model) | le modèle demandé fait partie des modèles routés directement vers un compte payant |

### 7.5 Lire les quotas

poolgate apprend le quota de chaque abonnement par les réponses du fournisseur : chaque réponse porte la part utilisée de chaque fenêtre et l’heure de sa réinitialisation. Les pages « Comptes » et « Vue d’ensemble » les montrent sous forme de jauges, avec le seuil en trait vertical.

Deux autres moyens de les lire :

- « Lecture des quotas » (Quota checks), page « Réglages » : à intervalle fixe (désactivée par défaut ; de 1 minute à 24 heures), poolgate demande directement à chaque fournisseur, en lecture seule, les quotas ou la dépense de chaque compte connecté. Ces lectures ne consomment aucun quota et s’identifient comme poolgate (`poolgate/<version>`). Un fournisseur peut les refuser : le compte l’indique (« Lecture refusée par … »), sans autre effet.
- « Actualiser les quotas » (Refresh quotas), page « Comptes », lit tous les comptes une fois.

Les jauges d’un abonnement :

- « Session 5 h » (Session (5h)) et « Hebdomadaire 7 j » (Weekly (7d)), avec l’heure de réinitialisation ;
- le quota hebdomadaire propre à un modèle, quand l’offre en a un ;
- « pas de fenêtre 5 h » (no 5h window) quand l’offre n’en a pas ;
- « pas encore mesuré » (not measured yet) tant qu’aucune requête ni lecture n’a lu cette fenêtre ;
- « non communiqué » (not reported) quand la dernière lecture ne donnait aucun chiffre pour cette fenêtre.

Pour un compte ChatGPT, OpenAI ne dit pas combien de temps la connexion reste valable : l’interface affiche « Connexion : durée non communiquée » (Sign-in: duration not stated).

### 7.6 États d’un compte

| État | Sens | Que faire |
|---|---|---|
| « Disponible » (Available) | le compte sert les requêtes | rien |
| « Proche du seuil » (Near threshold) | une fenêtre approche du seuil de bascule | rien ; les nouvelles sessions iront bientôt ailleurs |
| « Quota épuisé » (Quota exhausted), « reprend … » | le fournisseur a refusé faute de quota ; le compte est écarté jusqu’à l’heure affichée | attendre |
| « Connexion requise » (Sign-in required) | la connexion a expiré ou a été révoquée | « Se reconnecter » |
| « Désactivé » (Disabled) | vous l’avez désactivé | le réactiver |
| « Clé refusée » (Key refused) | le fournisseur a refusé la clé API d’un compte payant | « Remplacer la clé » (Replace key) par une clé valable |

« Modèles refusés par l’offre » (Models refused by the plan), sur un compte ChatGPT, liste les modèles que son offre ne sert pas.

### 7.7 Quand un compte échoue

Pour une requête, poolgate essaie au plus 6 abonnements et 2 comptes payants, l’un après l’autre, avant d’abandonner. Ce qui arrive au compte dépend de la réponse du fournisseur :

- **À court de quota (429 qui nomme une fenêtre épuisée).** Le compte est écarté jusqu’à l’heure que donne le fournisseur, et la requête passe au compte suivant ; la session aussi. Quand seule la fenêtre hebdomadaire propre à un modèle est épuisée, le compte continue de servir les autres modèles.
- **Limite de débit courte (tout autre 429).** La réponse va au client telle quelle ; le client attend et réessaie, et le compte reste en service.
- **Connexion refusée (401).** poolgate renouvelle la connexion une fois et réessaie. Si le nouveau jeton est refusé aussi, la requête passe au compte suivant. Quand le fournisseur refuse le renouvellement lui-même, le compte passe en « Connexion requise ».
- **Compte refusé (403).** Quand le fournisseur dit pourquoi (compte à vérifier, suspendu ou désactivé), le compte est écarté jusqu’à ce qu’il soit reconnecté, et sa ligne dans l’interface montre le message du fournisseur (« Refusé par … »). Sans raison, il est écarté 5 minutes.
- **Modèle hors de l’offre (ChatGPT).** Un compte ChatGPT dont l’offre ne sert pas un modèle n’est plus interrogé pour ce modèle pendant 24 heures.
- **Fournisseur injoignable.** La requête passe au compte suivant ; si aucun ne répond, le client reçoit `poolgate: no account could be reached (...)`.

Référence complète : [accounts-and-pools.md](../accounts-and-pools.md).

---

## 8. Comptes payants (clé API)

Un compte à clé API est payé au jeton. poolgate ne s’en sert que pour les requêtes de Claude Code qui demandent un modèle (`/v1/messages`), seulement pour les clés d’appareil qui ont « Autoriser les comptes payants », et seulement dans deux cas :

- **« Secours payant » :** aucun abonnement de la route de la clé ne peut servir la requête (tous à court de quota, déconnectés ou au-delà de leurs limites) ;
- **« Modèle routé » :** le modèle demandé fait partie des « Modèles routés directement » (Directly routed models) du compte ; une telle requête va au compte payant avant tout abonnement.

Comme tout compte, un compte payant ne sert que les clés dont la route contient un de ses pools. Le comptage de tokens (`count_tokens`) et les requêtes du Codex CLI ne vont jamais à un compte payant.

### 8.1 Ajouter une clé API

Page « Comptes », « Ajouter un compte », « Clé API (OpenRouter, payant) » (API key (OpenRouter, paid)) :

| Champ | Contenu |
|---|---|
| « Fournisseur » (Provider) | OpenRouter, ou « Autre (API Messages d’Anthropic) » (Other (Anthropic Messages API)) pour tout fournisseur qui parle l’API Messages d’Anthropic |
| « Adresse de base » (Base URL) | fixée à `https://openrouter.ai/api` pour OpenRouter. Pour un autre fournisseur, son adresse de base : `https://` (ou `http://` vers la machine du serveur elle-même), sans « / » final. poolgate y ajoute `/v1/messages` |
| « Envoi de la clé » (Key header) | en-tête `Authorization: Bearer` (par défaut pour OpenRouter) ou en-tête `x-api-key` (par défaut pour un autre fournisseur) |
| « Clé API » (API key) | gardée chiffrée et jamais réaffichée. Une clé OpenRouter est lue une fois chez OpenRouter avant l’enregistrement : si OpenRouter répond 401, elle n’est pas enregistrée ; tout autre échec est affiché sur le compte et la clé est gardée. Une clé d’un autre fournisseur n’est pas essayée |
| « Plafond quotidien » (Daily cap) | obligatoire : ce que le compte peut dépenser par jour UTC, en USD, supérieur à 0 et au plus 10 000, avec au plus 6 décimales |
| « Modèles servis » (Models served) | les modèles qu’il peut servir, un motif par ligne ; `*` remplace n’importe quelle suite de caractères. Vide : tous les modèles |
| « Modèles routés directement » | les modèles qui vont à ce compte avant tout abonnement |
| « Correspondance des modèles » (Model mapping) | une ligne par modèle, `modèle demandé = modèle chez le fournisseur` |
| « Champs retirés de la requête » (Fields removed from requests) | des champs de premier niveau de la requête, retirés avant l’envoi. Par défaut `metadata` pour OpenRouter, pour que l’identifiant de compte de l’ordinateur n’aille pas chez un tiers |
| « Prix » (Prices) | utilisés seulement quand le fournisseur ne donne pas le coût : un motif, puis les prix en USD par million de tokens de l’entrée, de la sortie, du cache lu et du cache écrit ; le premier motif qui correspond s’applique |

Exemple pour OpenRouter, qui nomme ses modèles `fournisseur/modèle` :

```text
claude-sonnet-5 = anthropic/claude-sonnet-5
```

dans « Correspondance des modèles », et dans « Prix » :

```text
*claude-sonnet-5* 3 15 0.3 3.75
```

Une requête dont le modèle n’est pas dans la correspondance part avec son nom d’origine. Les motifs de prix portent sur le nom de modèle que donne la réponse du fournisseur, qui peut être le nom chez le fournisseur : un motif comme `*claude-sonnet-5*` couvre les deux formes. Les montants de l’exemple sont à remplacer par les prix réels du fournisseur.

### 8.2 Ce que coûte une requête payante

poolgate inscrit dans l’historique le coût de chaque requête payante, depuis la première source disponible :

1. le coût indiqué par le fournisseur dans la réponse ;
2. pour OpenRouter, le coût lu ensuite chez OpenRouter ;
3. le coût calculé avec les « Prix » du compte ;
4. sinon le coût reste inconnu, et la page « Usage » compte ces requêtes à part.

Pour OpenRouter, poolgate lit aussi le compteur de dépense de la clé, après les requêtes payantes au plus toutes les 30 secondes, et retient le plus grand de ce compteur et de sa propre somme. Les crédits OpenRouter comptent pour des dollars.

Les montants apparaissent dans « Dépense du jour » (Spend today) sur la page « Vue d’ensemble », dans la colonne « Coût » (Cost) de la page « Usage », avec un badge « Payant » (Paid), et par clé sur la page « Clés ».

### 8.3 Plafonds

- Le « Plafond quotidien » du compte et le « Plafond quotidien de la clé » sont vérifiés avant chaque requête. Une fois l’un atteint, le compte (ou, pour le plafond de la clé, tout compte payant pour cette clé) ne reçoit plus de requête jusqu’à 00:00 UTC.
- Ce sont des plafonds souples : les requêtes déjà admises vont à leur terme, et une journée peut finir un peu au-dessus. Un coût inconnu compte pour 0.
- **Le seul plafond strict est celui du fournisseur.** Fixez aussi une limite de crédit ou de dépense sur la clé API chez le fournisseur.

Quand seuls des comptes payants plafonnés pouvaient servir, le client reçoit `poolgate: daily spend limit reached (account)`, ou `(key)`.

### 8.4 Quand le fournisseur refuse

| Réponse | Effet |
|---|---|
| 402 (crédit épuisé) | le compte est écarté jusqu’à 00:00 UTC et la requête passe à un autre compte ; ajoutez du crédit chez le fournisseur |
| 403 pour un budget ou une limite fixés chez le fournisseur | même chose |
| autre 403 | la réponse va au client telle quelle |
| 401 (clé refusée) | le compte affiche « Clé refusée » jusqu’à ce que vous lui donniez une nouvelle clé avec « Remplacer la clé » |
| 429 | la réponse va au client telle quelle ; le client attend et réessaie |

Référence complète : [accounts-and-pools.md](../accounts-and-pools.md#paid-accounts).

---

## 9. Référence courte

Cette partie résume ce qu’on règle le plus souvent. La liste complète de chaque commande, option, variable, réglage, limite, fichier et route HTTP, avec sa valeur par défaut, est dans [configuration.md](../configuration.md) (en anglais).

### 9.1 Les commandes

| Commande | Où | Ce qu’elle fait |
|---|---|---|
| `poolgate serve` | le serveur | fait tourner la passerelle : écoute des appareils et écoute d’administration |
| `poolgate admin-token` | le serveur | émet un nouveau jeton d’administration ; l’ancien cesse de fonctionner |
| `poolgate backup --to <DOSSIER>` | le serveur | copie cohérente de la base et de la clé maîtresse dans un nouveau dossier, serveur en marche ou non |
| `poolgate healthcheck` | le serveur | demande à l’écoute d’administration si le serveur tourne ; code 0 et aucune sortie s’il répond |
| `poolgate login --server <URL>` | tout ordinateur avec un navigateur | connecte un compte à un serveur qui tourne ailleurs |
| `poolgate setup` | chaque ordinateur | dirige Claude Code et le Codex CLI vers le serveur ; `--undo` remet tout |
| `poolgate claude`, `poolgate codex` | chaque ordinateur | lance Claude Code ou le Codex CLI à travers poolgate |
| `poolgate run -- <COMMANDE>` | chaque ordinateur | lance une commande avec l’environnement de poolgate |
| `poolgate --pool <NOM> claude`, `codex` ou `run -- <COMMANDE>` | chaque ordinateur | comme ci-dessus, servi par ce seul pool de la route de la clé (section [5.4](#54-un-pool-pour-un-lancement)) ; le serveur doit avoir poolgate 0.3.0 ou plus récent |
| `poolgate doctor` | chaque ordinateur | vérifie l’installation de l’ordinateur ; ne change rien |
| `poolgate update` | tout ordinateur dont le programme vient d’une version publiée | met le programme à jour vers la dernière version, après avoir vérifié sa somme SHA-256 publiée ; `--check` dit seulement s’il en existe une plus récente |
| `poolgate --version`, `poolgate help <COMMANDE>` | partout | la version, l’aide d’une commande |

### 9.2 Options de `poolgate serve`

Chaque option peut aussi venir de sa variable d’environnement ; l’option l’emporte, et une variable vide compte comme absente. Une valeur inutilisable arrête le serveur au démarrage, avec un message qui nomme l’option ou la variable, jamais la valeur.

| Option | Variable | Défaut | Rôle |
|---|---|---|---|
| `--listen` | `POOLGATE_LISTEN` | `127.0.0.1:8080` | adresse et port de l’écoute des appareils |
| `--admin-listen` | `POOLGATE_ADMIN_LISTEN` | `127.0.0.1:8081` | adresse et port de l’interface web et de l’API d’administration ; différents de `--listen` |
| `--data-dir` | `POOLGATE_DATA_DIR` | `./data` | dossier de la base et, sauf `--master-key-file`, de la clé maîtresse |
| `--master-key-file` | `POOLGATE_MASTER_KEY_FILE` | `<dossier de données>/master.key` | la clé maîtresse ailleurs : autre volume, ou secret de conteneur |
| `--public-url` | `POOLGATE_PUBLIC_URL` | `http://` suivi de l’adresse d’écoute | début de l’adresse donnée aux ordinateurs ; l’adresse publique enregistrée dans l’interface l’emporte |
| `--admin-url` | `POOLGATE_ADMIN_URL` | aucune | adresse à laquelle vous ouvrez l’interface web ; seulement affichée au démarrage |
| `--trusted-proxy` (à répéter) | `POOLGATE_TRUSTED_PROXIES` (séparées par des virgules) | aucun | proxys inverses dont l’en-tête `X-Forwarded-For` nomme le client (section [10.5](#105-proxys-inverses-et-proxys-de-confiance)) |
| `--max-connections` | `POOLGATE_MAX_CONNECTIONS` | `1024` | connexions simultanées sur l’écoute des appareils, toutes adresses confondues (1 à 65536) |
| `--connections-per-source` | `POOLGATE_CONNECTIONS_PER_SOURCE` | `256` | connexions simultanées depuis une même adresse (1 à 65536) |
| `--key-in-flight` | `POOLGATE_KEY_IN_FLIGHT` | `64` | requêtes en cours par clé sans limite propre (1 à 1024) |
| `--auth-failures` | `POOLGATE_AUTH_FAILURES` | `10` | échecs d’authentification en une minute qui bloquent une adresse (0 à 1000 ; `0` désactive le blocage) |
| `--auth-lockout-secs` | `POOLGATE_AUTH_LOCKOUT_SECS` | `60` | durée du blocage, en secondes (1 à 86400) |

Le serveur écrit son journal sur la sortie d’erreur. La variable `RUST_LOG` en règle le niveau (`RUST_LOG=debug`, `RUST_LOG=warn`) ; par défaut `info`. L’image de conteneur fixe `POOLGATE_LISTEN=0.0.0.0:8080`, `POOLGATE_ADMIN_LISTEN=0.0.0.0:8081`, `POOLGATE_DATA_DIR=/data` et `POOLGATE_IN_CONTAINER=1`. Les variables propres aux fichiers Compose (`POOLGATE_BIND`, `POOLGATE_VERSION` et d’autres) sont décrites dans [deploy/README.md](../../deploy/README.md#configuration).

### 9.3 Réglages de l’interface

Page « Réglages » ; ils s’appliquent tout de suite, survivent à un redémarrage et s’enregistrent avec « Enregistrer » (Save).

| Réglage | Défaut | Valeurs |
|---|---|---|
| « Seuil de bascule » | 95 % | 50 % à 100 % |
| « Répartition des sessions » | « Équilibrée » | « Regroupée », « Équilibrée », « Chacun son tour », « Adaptative » |
| « Durée d’affinité des sessions » | 1 heure | 1 minute à 7 jours |
| « Lecture des quotas » | « Désactivée » (Off) | désactivée, ou 1 minute à 24 heures |
| « Conservation de l’historique » (History retention) | 90 jours | 0 à 3 650 jours ; 0 garde tout. Les lignes plus anciennes sont effacées au démarrage, puis toutes les heures |
| « Adresse publique » | `--public-url`, sinon `http://` suivi de l’adresse d’écoute | `http://` ou `https://`, sans « / » final, sans « ? » ni « # », sans identifiant ni mot de passe |
| « Demandes de clé depuis les ordinateurs » | « Quand je les ouvre » | « Quand je les ouvre », « Toujours », « Désactivées » |

### 9.4 Variables lues sur les ordinateurs

| Variable | Rôle |
|---|---|
| `POOLGATE_URL` | l’adresse d’une clé ; quand elle est définie, elle l’emporte sur le fichier client, sans vérification ni repli |
| `POOLGATE_POOL` | le pool qui sert un lancement de `poolgate claude`, `poolgate codex` ou `poolgate run` sans `--pool`. Seule une valeur vide compte comme absente ; les espaces ne sont pas retirés, et une valeur faite d’espaces est refusée comme nom de pool. Les autres commandes ne s’en servent pas |
| `POOLGATE_CLIENT_DIR` | dossier des fichiers client de poolgate, à la place de `%APPDATA%\poolgate` ou `~/.config/poolgate` |
| `CLAUDE_CONFIG_DIR` | dossier de configuration de Claude Code, par défaut `~/.claude` |
| `CODEX_HOME` | dossier de configuration du Codex CLI, par défaut `~/.codex` |
| `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, `NO_PROXY` | avec un proxy, poolgate ajoute l’hôte du serveur à `NO_PROXY` |
| `POOLGATE_ADMIN_TOKEN` | le jeton d’administration de `poolgate login`, sans `--token-file` |

### 9.5 Fichiers

Sur le serveur, dans le dossier de données :

| Fichier | Contenu |
|---|---|
| `poolgate.db` | la base : comptes, clés, réglages, historique. `poolgate.db-wal` et `poolgate.db-shm` l’accompagnent pendant que le serveur tourne |
| `master.key` (ou le fichier de `--master-key-file`) | la clé qui chiffre chaque identifiant enregistré ; sans elle, la base ne s’ouvre pas |
| `admin-token.txt` | le premier jeton, écrit au premier démarrage sans terminal. À copier, puis à supprimer |
| `poolgate.db.v<N>.bak` | la base d’avant une mise à jour de son schéma, `<N>` étant l’ancienne version du schéma |

Sous Linux et macOS, `master.key`, `admin-token.txt`, les sauvegardes, une base que poolgate crée et la copie faite avant une mise à niveau du schéma ne sont lisibles que par leur propriétaire ; sous Windows, leur liste d’accès est limitée à l’utilisateur courant, à SYSTEM et aux Administrateurs. Une base qui existe déjà garde les droits qu’elle a.

Sur chaque ordinateur, dans le dossier client : `client.json` (écrit par `setup`), `launch-state.json` (l’adresse qui a répondu en dernier) et `claude-settings-<…>.json` (écrits par `poolgate claude` quand il faut passer `--settings` à Claude Code, un par adresse de serveur, plus un par pool choisi au lancement à cette adresse).

### 9.6 Quelques limites fixes

| Limite | Valeur |
|---|---|
| Plus grosse requête acceptée | 64 MiB (413 au-delà) |
| Pause la plus longue dans le corps d’une requête | 60 s (408 au-delà) |
| Temps le plus long pour envoyer tout le corps | 10 min (408 au-delà) |
| Corps de requêtes gardés en mémoire à la fois | 256 MiB ; 10 s d’attente au plus pour avoir de la place (503 au-delà) |
| Connexions sur l’écoute d’administration | 128 en tout, 16 par adresse |
| Temps laissé aux requêtes en cours à l’arrêt | 30 s |
| Abonnements / comptes payants essayés pour une requête | 6 / 2 |
| Durée de vie d’une demande de clé | 10 min |
| Demandes de clé en attente | 8 sur le serveur, 3 par adresse |
| Durée de vie d’une connexion commencée dans l’interface | 15 min |
| Attente de `poolgate login` et de l’approbation d’une demande de clé | 10 min |
| Attente d’un lanceur pour chaque adresse / de `setup` pour la vérification | 2 s / 5 s |

---

## 10. Sécurité

L’essentiel :

- poolgate parle **HTTP en clair**. Gardez les deux écoutes sur une machine, un réseau local ou un VPN privé de confiance, ou mettez un proxy inverse TLS devant l’écoute des appareils.
- La **clé d’appareil** dans l’adresse de chaque ordinateur et le **jeton d’administration** sont des secrets au porteur : qui en détient un peut s’en servir de partout où l’écoute est joignable.
- L’**écoute d’administration** (interface web et API) contrôle tout. Ne la publiez jamais sur internet.
- Un petit serveur **ne peut pas absorber une attaque volumétrique**. Seuls un VPN, ou un service de filtrage placé devant, le peuvent ; et un tel service lit le trafic.

Pour signaler une faille, suivez [SECURITY.md](../../SECURITY.md) : en privé, jamais dans un ticket public.

### 10.1 Les secrets et ce qu’ils protègent

| Secret | Où il vit | Ce qu’il ouvre | Comment il est gardé |
|---|---|---|---|
| Clé d’appareil, `<10 caractères hexadécimaux>.<secret>` | dans l’adresse d’un ordinateur | les requêtes vers les comptes de la route de la clé, dans ses limites | le serveur ne garde qu’une empreinte SHA-256 du secret et la compare en temps constant. Le secret n’est montré qu’une fois |
| Jeton d’administration | votre gestionnaire de mots de passe, et l’onglet de l’interface web | tout : comptes, clés, réglages, historique | le serveur ne garde qu’une empreinte SHA-256, comparée en temps constant. Il voyage dans l’en-tête `Authorization`, jamais dans un cookie |
| Clé maîtresse, `master.key` | le dossier de données, ou le fichier de `--master-key-file` | les connexions des comptes et les clés API enregistrées | 32 octets aléatoires ; chaque identifiant enregistré est chiffré avec XChaCha20-Poly1305 sous cette clé |
| Connexions des comptes et clés API | la base, chiffrées | les comptes eux-mêmes, chez leur fournisseur | jamais réaffichées, jamais écrites dans le journal |

Les clés d’appareil et le jeton sont des valeurs aléatoires de 256 bits : les deviner n’est pas une attaque réaliste. Le blocage ci-dessous ralentit encore celui qui essaie, et rend ses essais visibles dans le journal.

Une copie de `poolgate.db` sans `master.key` ne révèle aucune connexion ni aucune clé API, mais contient l’historique, les noms des comptes et des clés et les réglages. Une copie de tout le dossier de données, clé maîtresse comprise, ouvre tout : traitez les sauvegardes et les instantanés de disque comme des secrets.

### 10.2 Ce qu’un inconnu peut atteindre

Quelqu’un qui joint l’écoute des appareils sans clé peut :

- apprendre qu’un poolgate tourne là : `HEAD /d/<texte>/api/hello` répond 200 sans clé, quel que soit le texte après `/d/`, et chaque réponse d’erreur commence par `poolgate: ` ;
- envoyer de mauvaises clés, chacune refusée par `poolgate: unknown or disabled device key` et comptée pour le blocage de son adresse ;
- déposer une demande de clé (`POST /enroll`) pendant que les demandes sont ouvertes ; elle ne donne rien tant que vous ne l’approuvez pas, après avoir comparé les codes ;
- ouvrir des connexions, dans les limites de connexions.

Quelqu’un qui joint l’écoute d’administration sans jeton peut charger les fichiers de l’interface web et `GET /api/health`, qui répond `{"ok":true}` et rien d’autre. Toute autre route de l’API répond 401, et les mauvais jetons comptent pour le blocage. Les réponses de l’écoute d’administration portent des en-têtes qui empêchent un autre site de l’afficher dans un cadre ; et comme le jeton n’est pas un cookie, une page que vous visitez ne peut pas agir à votre place.

### 10.3 HTTP en clair

poolgate n’a pas de TLS à lui. Entre un ordinateur et le serveur, la clé d’appareil (dans le chemin de l’adresse), chaque prompt et chaque réponse passent en clair. Entre un navigateur et l’écoute d’administration, le jeton passe en clair. Qui peut observer ce réseau peut copier la clé ou le jeton et les réutiliser.

C’est acceptable sur la machine elle-même, sur un réseau local où vous faites confiance à chaque appareil, et dans un VPN maillé comme Tailscale ou WireGuard, qui chiffre lui-même le trafic. Ce ne l’est pas sur un réseau public, un réseau de bureau partagé ou internet.

`poolgate serve` avertit au démarrage quand une écoute est joignable par d’autres machines (`WARNING: the device listener on 0.0.0.0:8080 is reachable from other machines and speaks plain HTTP: ...`). Les commandes de l’ordinateur refusent une adresse `http://` dont la machine n’est ni l’ordinateur lui-même ni sur un réseau privé, sauf avec `--insecure-http`.

Entre le serveur et les fournisseurs, poolgate utilise HTTPS. Le fournisseur du compte qui sert une requête voit cette requête et sa réponse, comme il les verrait sans poolgate.

### 10.4 Publier sur internet

Ne publiez jamais le port 8080 ou 8081 sur une adresse publique. Pour utiliser poolgate hors de chez vous, de la voie la plus sûre à la moins sûre :

1. **Un VPN maillé** (recette `tailscale/`). Rien n’écoute sur internet ; seuls les appareils de votre propre réseau privé atteignent le serveur.
2. **Un proxy inverse TLS** sur un serveur qui a un nom de domaine (recettes `vps/`, `vps-admin/` et `traefik/`). Le port 443 est ouvert à tout internet, mais le proxy ne transmet que les chemins des appareils, `/d/...`. L’interface web reste joignable par SSH seulement (`vps/`), ou sur un nom à elle pour les navigateurs qui présentent un certificat client (`vps-admin/`). Chaque clé d’appareil est alors utilisable de partout : une clé divulguée pèse plus lourd. Donnez à chaque clé des « Sources autorisées » (Allowed sources) quand les adresses de l’ordinateur sont connues, et des limites.
3. **Un tunnel tiers** (recette `cloudflare/`), quand le serveur n’accepte aucune connexion entrante. Le fournisseur du tunnel déchiffre tout le trafic sur ses propres serveurs : il voit chaque prompt, chaque réponse et chaque clé d’appareil.

[deploy/README.md](../../deploy/README.md) (en anglais) donne chaque recette, prête à copier, avec ce qu’un inconnu peut atteindre et le risque qui demeure. Aucune recette pour internet ne publie `/enroll`.

poolgate ne vérifie pas lui-même de certificat client ; un proxy inverse devant lui peut le faire. Les commandes de poolgate sur l’ordinateur (`setup`, `doctor` et la vérification des lanceurs) n’en présentent aucun : derrière un proxy qui en exige un, utilisez `poolgate setup --url "..." --offline`, et attendez-vous à ce que `poolgate doctor` et les lanceurs disent le serveur injoignable. Le détail, avec les variables que documentent Claude Code et le Codex CLI, est dans [security.md](../security.md#client-certificates).

### 10.5 Proxys inverses et proxys de confiance

Derrière un proxy inverse, toutes les connexions viennent du proxy. Or poolgate compte plusieurs choses par adresse de client : le blocage après des échecs d’authentification, les connexions par adresse, les demandes de clé en attente. S’il prend le proxy pour le client, un inconnu qui envoie dix mauvaises clés bloque tous vos ordinateurs, encore et encore, et tous les clients partagent les mêmes limites.

Dites à poolgate quel proxy croire :

```sh
poolgate serve --trusted-proxy 172.29.53.2
```

ou, dans un conteneur, `POOLGATE_TRUSTED_PROXIES=172.29.53.2` (plusieurs valeurs séparées par des virgules). Pour une connexion qui vient d’une adresse de confiance, poolgate lit les en-têtes `X-Forwarded-For` en partant de la droite, saute les adresses de confiance et prend la première autre comme client. Il ne lit jamais l’en-tête `Forwarded`. Un proxy de confiance n’est soumis qu’à la limite totale de connexions, pas à celle par adresse.

Faites confiance à l’adresse de votre proxy seulement, jamais à tout un réseau : n’importe quelle machine d’une plage de confiance pourrait envoyer son propre `X-Forwarded-For` et choisir l’adresse que voit poolgate. Le proxy doit remplacer ou compléter `X-Forwarded-For`, comme le font Caddy et Traefik, et doit voir lui-même les vraies adresses des clients ([deploy/README.md](../../deploy/README.md#client-addresses-and-trusted-proxies) explique comment le vérifier).

Quand poolgate reçoit `X-Forwarded-For` d’une adresse qui n’est pas de confiance, il écrit un avertissement qui la nomme (`a request carries X-Forwarded-For from a peer that is not a trusted proxy`). Si c’est votre proxy, c’est l’adresse à déclarer. Au démarrage, avec l’écoute des appareils sur une adresse autre que de bouclage et aucun proxy de confiance, poolgate affiche une ligne `NOTE` à ce sujet.

poolgate compte une adresse IPv4 seule, et une adresse IPv6 par son `/64`, puisqu’un foyer ou une machine a d’ordinaire tout un `/64`.

### 10.6 Échecs d’authentification et blocage

Un échec d’authentification, c’est :

- une clé d’appareil mal formée, inconnue (clé supprimée comprise) ou dont le secret est faux (ancien secret après un renouvellement compris) ;
- une clé valable utilisée depuis une adresse hors de ses « Sources autorisées » ;
- un mauvais jeton d’administration.

Le bon secret d’une clé désactivée reçoit la même réponse mais ne compte pas, pour qu’un ordinateur dont vous avez désactivé la clé ne bloque pas son adresse. Une requête sans jeton du tout ne compte pas non plus, ni un ordinateur qui attend l’approbation de sa demande de clé.

Quand 10 échecs arrivent d’une même adresse en 60 secondes, cette adresse est refusée pendant 60 secondes sur cette écoute, même avec une clé valable : la réponse est HTTP 429 `too many failed authentications from this address; try again later`, avec un en-tête `Retry-After`. Les deux écoutes comptent à part.

`--auth-failures` (0 à 1000 ; `0` désactive le blocage, les échecs restent journalisés) et `--auth-lockout-secs` (1 à 86400) changent ces seuils. Sur un serveur joignable depuis internet, un seuil plus bas et un blocage plus long ralentissent celui qui devine. Si ce sont vos propres ordinateurs qui se bloquent, cherchez celui qui a une ancienne clé avant de relever le seuil.

### 10.7 Limites par clé d’appareil

Chaque clé peut avoir ses propres « Limites », page « Clés ». Elles bornent ce que peut faire une clé divulguée, ou un script emballé sur un ordinateur.

| Limite | Valeurs | Quand elle est atteinte |
|---|---|---|
| « Sources autorisées » (Allowed sources) | jusqu’à 16 adresses ou plages, une par ligne, comme `192.168.1.0/24` ou `100.64.0.5` | depuis toute autre adresse, HTTP 403 `poolgate: this device key is not accepted from this address`, compté pour le blocage et journalisé |
| « Requêtes simultanées » (Requests at once) | 1 à 1024 ; par défaut `--key-in-flight` du serveur, 64 | HTTP 429 `poolgate: too many requests in flight for this key` |
| « Requêtes par minute » (Requests per minute) | 1 à 100000 | HTTP 429 `poolgate: this device key is limited to N requests per minute`, avec `Retry-After` |
| « Tokens par jour » (Tokens per day) | 1 à 1000000000000 | HTTP 429 `poolgate: this device key has used its N tokens for today; ...` ; tokens d’entrée, de sortie et de cache par jour UTC. Les requêtes déjà en cours vont à leur terme : le jour peut finir au-dessus de la limite d’autant que ces requêtes en consomment, jusqu’à « Requêtes simultanées » fois la taille d’une requête. Une réponse que le client quitte avant sa fin compte ce qu’elle a dit de son usage, ou à défaut un token pour 4 octets envoyés et relayés ; ce compte estimé n’est pas gardé après un redémarrage du serveur, qui relit l’historique |
| « Autoriser les comptes payants » et « Plafond quotidien de la clé » | non ; un montant en USD | les comptes payants ne servent la clé que si c’est autorisé, et au plus le plafond par jour UTC |

Les limites par minute et par jour ne comptent que les requêtes de modèle, pas le comptage de tokens ni la liste des modèles. Les requêtes d’une clé vers des chemins que poolgate ne sert pas reçoivent 404 et sont journalisées, au plus 10 lignes par clé et par minute. Pour borner ce que fait une clé divulguée, réglez ensemble « Tokens par jour », « Requêtes par minute » et « Requêtes simultanées ». Les requêtes refusées par ces limites apparaissent dans l’historique, au plus 60 lignes par clé et par minute. Les sources autorisées ne marchent que là où poolgate voit la vraie adresse de l’ordinateur : sur le réseau local, derrière un proxy de confiance, ou sur un VPN dont la connexion arrive à poolgate avec l’adresse de l’ordinateur. Avec la recette `tailscale/` (mode espace utilisateur), poolgate voit chaque appareil du tailnet comme `127.0.0.1` : une source autorisée `100.64.0.5` y refuse tout, et `127.0.0.1` y laisse passer tous les appareils. Là, ce sont les règles d’accès du tailnet qui choisissent les appareils. Il en va de même pour un port publié par Docker sur un hôte qui remet chaque connexion au conteneur depuis la passerelle du pont (certains NAS, Docker sans root, Docker Desktop) : poolgate voit tous les ordinateurs comme `172.x.0.1`. La ligne `WARN` journalisée pour une clé refusée donne l’adresse que poolgate a vue.

### 10.8 Ce que contiennent le journal et l’historique

Le **journal du serveur** (sortie d’erreur, ou `docker compose logs`) contient une ligne `request` par requête (id de la clé, id du compte, pool, modèle, statut, nombre d’essais, durée, texte d’erreur de poolgate), les avertissements sur les échecs d’authentification (avec l’écoute et l’adresse du client, au plus une ligne par adresse toutes les 10 secondes et 20 lignes en tout toutes les 10 secondes) et les avertissements sur les comptes. Il ne contient jamais le secret d’une clé d’appareil, un jeton d’administration, une connexion, une clé API, ni le corps d’une requête ou d’une réponse. Seule exception : le premier jeton d’administration, que `poolgate serve` affiche sur la sortie standard quand c’est un terminal.

L’**historique** (page « Requêtes », `GET /api/requests`, l’export) garde une ligne par requête : heure, clé et son étiquette de propriétaire, compte, pool, modèle, identifiant de session envoyé par le client, chemin, statut, durée, essais, tokens, coût sur un compte payant, texte d’erreur de poolgate. Il ne garde ni prompt, ni réponse, ni adresse de client.

### 10.9 Les secrets sur chaque ordinateur

`poolgate setup` écrit l’adresse de la clé, clé comprise, dans `client.json`, dans le `settings.json` de Claude Code et dans le `config.toml` du Codex CLI ; sous Linux et macOS, les fichiers et dossiers qu’il crée ne sont lisibles que par leur propriétaire. Qui peut lire votre dossier personnel peut lire la clé : c’est la même exposition que les fichiers de connexion que Claude Code et le Codex CLI y gardent eux-mêmes.

Quand `poolgate codex` passe par une autre adresse que celle du bloc de `config.toml`, il la donne au Codex CLI en arguments (`-c model_providers.poolgate.base_url=...`), clé comprise. Sur une machine partagée sous Linux ou macOS, les autres utilisateurs peuvent lire les arguments d’un processus : n’y utilisez que la première adresse, celle du fichier, ou une clé limitée par ses « Sources autorisées ».

### 10.10 Ce contre quoi poolgate ne protège pas

- **Qui voit le trafic** d’une écoute en HTTP clair : il lit la clé, le jeton, les prompts et les réponses.
- **Qui détient une clé d’appareil** : il utilise vos comptes, dans les limites de la clé, jusqu’à ce que vous la désactiviez ou la renouveliez. Avec le jeton d’administration, il contrôle tout, y compris où partent les requêtes.
- **Qui contrôle le serveur**, son compte root ou son dossier de données : il lit la clé maîtresse, chaque connexion et chaque requête en mémoire.
- **Les fournisseurs** : ils voient les requêtes qui leur arrivent et décident de ce qu’ils font des comptes. poolgate n’est pas affilié à Anthropic ni à OpenAI, et rien de ce qu’il fait ne garantit qu’un fournisseur accepte cet usage.
- **Un proxy, un tunnel ou un CDN qui termine TLS devant poolgate** : il lit tout ce qui passe, clés d’appareil comprises.
- **Un déluge de trafic.** Les limites de poolgate arrêtent un client qui se comporte mal ou quelqu’un qui devine, pas un flot. Quand assez de trafic arrive pour saturer le lien réseau ou le processeur du serveur, aucun réglage n’y fait rien : les paquets sont perdus avant que poolgate les voie, avec les requêtes de vos propres ordinateurs. Seuls aident le fait de ne pas être joignable (réseau local, VPN maillé) ou un service de filtrage placé devant, qui termine TLS et lit donc tout le trafic. Si aucun des deux ne vous convient, gardez poolgate hors d’internet.
- **Un logiciel malveillant sur un ordinateur** : il peut lire la clé dans les fichiers de l’ordinateur, comme il pourrait lire les connexions des clients.

### 10.11 Si un secret fuit

| Ce qui a fui | Que faire |
|---|---|
| Une clé d’appareil | Page « Clés », « Renouveler le secret » (l’ordinateur a alors besoin de la nouvelle adresse : lancez-y `poolgate setup --url "..."`) ou désactivez la clé. L’ancien secret cesse aussitôt de fonctionner |
| Le jeton d’administration | Lancez `poolgate admin-token` sur le serveur (section [3](#3-linterface-web-et-le-jeton-dadministration)). L’ancien jeton cesse aussitôt de fonctionner |
| `master.key` avec la base ou une sauvegarde | Considérez chaque connexion et chaque clé API enregistrée comme connue. Reconnectez chaque compte, fermez les anciennes sessions chez chaque fournisseur quand il le permet, révoquez et remplacez chaque clé API chez son fournisseur |
| `client.json` ou un fichier de réglages d’un client | Il contient une clé d’appareil : renouvelez-la |

### 10.12 Ce que poolgate change dans une requête

poolgate transmet une requête dans le format où le client l’a envoyée, sans rien traduire. Il change ceci, et rien d’autre :

- **L’adresse.** Le préfixe `/d/<clé>` est retiré, avec le segment `/pool/<nom>` qui le suit quand le chemin nomme un pool ; le reste du chemin et les paramètres sont ajoutés à l’adresse de base du compte qui sert la requête (pour un compte à clé API, son « Adresse de base » (Base URL)). La méthode ne change pas.
- **L’identifiant de connexion.** Les en-têtes `Authorization`, `x-api-key`, `Cookie` et `Proxy-Authorization` du client sont retirés, et l’identifiant de connexion du compte qui sert la requête est posé à leur place.
- **L’identifiant du compte.** Une requête nomme le compte pour lequel elle est envoyée. Pour un abonnement Claude, Claude Code écrit un identifiant de compte dans `metadata.user_id`, dans le corps. Quand ce champ le porte sous sa forme JSON (`"account_uuid":"<uuid>"`), poolgate y écrit celui du compte qui sert la requête, sans toucher à aucun autre octet du corps ; un `metadata.user_id` sous une autre forme part tel quel. Pour ChatGPT, poolgate pose l’en-tête `chatgpt-account-id` du compte qui sert la requête.
- **Les en-têtes de transport.** Les en-têtes qui décrivent une connexion (`Connection` et tout en-tête qu’il nomme, `Host`, `Content-Length`, `Transfer-Encoding` et semblables) et ceux qu’un proxy ou un CDN placé devant poolgate ajoute (`X-Forwarded-*`, `Forwarded`, `Via`, `X-Real-IP`, `CF-*`, `Tailscale-User-*` et semblables) ne sont pas transmis. `Accept-Encoding` vaut `identity`, parce que poolgate lit le nombre de tokens dans la réponse au passage, et une requête sans en-tête `Accept` reçoit `Accept: */*` du client HTTP de poolgate.
- **Sur un compte à clé API seulement.** Le nom du modèle est remplacé selon la « Correspondance des modèles » (Model mapping) du compte, et les champs listés dans « Champs retirés de la requête » (Fields removed from requests) sont retirés (section [8](#8-comptes-payants-clé-api)).

Tous les autres en-têtes et le reste du corps arrivent au fournisseur tels que le client les a envoyés. Quand un compte échoue ou n’a plus de quota, poolgate envoie la même requête au compte suivant de la route, avec l’identifiant de connexion et l’identifiant de ce compte. Les appels que poolgate fait pour lui-même (connexion, renouvellement de jeton, lecture des quotas) portent son propre `User-Agent`, `poolgate/<version>`.

### 10.13 Mettre à jour le programme

`poolgate update` ne tourne que quand vous le lancez ; poolgate ne cherche jamais de nouvelle version de lui-même. La commande parle à GitHub en HTTPS, vérifié avec les certificats auxquels l’ordinateur fait confiance, ne suit de redirection que vers une adresse HTTPS, et n’envoie rien d’autre que son `User-Agent`, `poolgate/<version>`. Elle télécharge l’archive d’une version et son fichier `.sha256`, refuse l’archive si les deux ne correspondent pas, n’en tire que le programme et les notices de licence, et lance une fois le nouveau programme avec `--version` avant de remplacer l’ancien. Elle n’installe jamais une version plus ancienne.

C’est la confiance que donnent les scripts d’installation. La somme vient de la même version que l’archive : elle détecte un téléchargement abîmé ou échangé, pas une version publiée par quelqu’un qui aurait pris le compte GitHub du projet ou son processus de publication, ni un proxy dont l’ordinateur accepte le certificat. Chaque archive et chaque script d’installation a aussi une attestation de provenance, que `poolgate update` ne vérifie pas. Pour la vérifier vous-même, téléchargez l’archive et son `.sha256` depuis la [page des versions](https://github.com/Djomobil/poolgate/releases) dans un dossier, lancez `gh attestation verify <archive> --repo Djomobil/poolgate` avec le GitHub CLI, puis lancez le script d’installation avec `POOLGATE_INSTALL_BASE_URL` sur ce dossier.

Référence complète : [security.md](../security.md).

---

## 11. Entretenir le serveur

Dans les exemples Docker, les commandes se lancent depuis le dossier qui contient `docker-compose.yml`, et le conteneur s’appelle `poolgate`. Dans les exemples avec le programme, le dossier de données est `/srv/poolgate/data` : mettez le vôtre.

### 11.1 Le jeton d’administration

Voir la section [3](#3-linterface-web-et-le-jeton-dadministration). Au premier démarrage avec un dossier de données vide, `poolgate serve` crée un jeton : dans un terminal, il l’affiche une fois ; sinon (conteneur, service), il l’écrit dans `admin-token.txt`, lisible par son seul propriétaire, et dit où. Si ce fichier ne peut pas être écrit, le jeton n’est pas affiché du tout : lancez alors `poolgate admin-token`. Lancez cette commande sous l’utilisateur qui fait tourner le serveur, et ajoutez `--master-key-file <chemin>` si le serveur lit sa clé maîtresse ailleurs.

### 11.2 La clé maîtresse

`master.key` chiffre chaque connexion et chaque clé API de la base. poolgate la crée au premier démarrage, à côté de la base ou au chemin donné par `--master-key-file`. C’est un fichier de 64 caractères hexadécimaux, lisible par son seul propriétaire.

Sans elle, la base ne s’ouvre pas : `poolgate serve` s’arrête avec `<dir> holds a database but no master.key: ...`. Il n’existe aucun moyen de retrouver les connexions enregistrées sans la clé qui les a scellées. Gardez-en une copie à l’écart du serveur, comme un mot de passe.

Pour la garder hors du volume de données, de sorte qu’une copie du volume seul n’ouvre rien, donnez à `--master-key-file` un chemin sur un autre volume, ou un secret de conteneur ; [deploy/README.md](../../deploy/README.md#configuration) montre le montage avec Docker. Un fichier de clé en lecture seule doit exister avant le premier démarrage. poolgate n’a pas de commande qui remplace la clé maîtresse d’une base existante.

### 11.3 Sauvegarder

`poolgate backup` écrit une copie cohérente de la base et de la clé maîtresse dans un nouveau dossier `poolgate-backup-<AAAAMMJJ>T<HHMMSS>Z` (heure UTC), dans le dossier donné par `--to`. Elle marche pendant que le serveur tourne : inutile de l’arrêter.

Avec Docker, en trois temps : écrire la sauvegarde, la copier hors du conteneur, puis la retirer du volume de données.

```sh
docker compose exec poolgate /usr/local/bin/poolgate backup --to /data/backups
docker compose cp poolgate:/data/backups ./backups
docker run --rm --volumes-from poolgate busybox rm -rf /data/backups
```

Avec le programme :

```sh
poolgate backup --data-dir /srv/poolgate/data --to /srv/poolgate/backups
```

Lancez-la sous l’utilisateur qui fait tourner le serveur, pour qu’elle puisse lire le dossier de données (avec le service de la section [2.3](#23-le-faire-tourner-comme-service-linux-systemd) : `sudo -u poolgate poolgate backup ...`, avec un dossier `--to` où cet utilisateur peut écrire). Ajoutez `--master-key-file <chemin>` si le serveur lit sa clé ailleurs : la sauvegarde contient toujours la clé, car une base sans elle est inutilisable.

La commande affiche `Backup written to <dossier>`, puis comment restaurer. La sauvegarde contient `poolgate.db` et `master.key`, qui ouvrent ensemble chaque connexion et chaque clé API : chiffrez vos sauvegardes, ou rangez leur `master.key` à part.

Une sauvegarde contient les connexions telles qu’elles étaient au moment de la prise. Les connexions des abonnements se renouvellent à l’usage : après la restauration d’une vieille sauvegarde, certains comptes peuvent demander « Se reconnecter ». Sauvegardez assez souvent pour que cela reste rare, par exemple chaque jour avec `cron` ou une tâche planifiée.

Ne copiez pas le dossier de données d’un serveur en marche avec une simple copie de fichiers : la copie peut saisir la base au milieu d’une écriture. Utilisez `poolgate backup`, ou arrêtez d’abord le serveur.

### 11.4 Restaurer

1. Arrêtez le serveur.
2. Mettez `poolgate.db` et `master.key` du dossier de sauvegarde dans un dossier de données vide.
3. Démarrez le serveur sur ce dossier.

Avec le service systemd de la section [2.3](#23-le-faire-tourner-comme-service-linux-systemd), dont l’utilisateur est `poolgate` (remplacez `<date>` par celle de la sauvegarde) :

```sh
sudo systemctl stop poolgate
sudo mkdir -p /srv/poolgate/data
sudo cp /srv/poolgate/backups/poolgate-backup-<date>/poolgate.db /srv/poolgate/data/
sudo cp /srv/poolgate/backups/poolgate-backup-<date>/master.key /srv/poolgate/data/
sudo chown -R poolgate: /srv/poolgate/data
sudo chmod 600 /srv/poolgate/data/master.key
sudo systemctl start poolgate
```

Le dossier de données doit être vide avant la copie : déplacez d’abord une ancienne `poolgate.db` et ses fichiers `poolgate.db-wal` et `poolgate.db-shm`. Les fichiers doivent appartenir à l’utilisateur qui fait tourner le serveur. Si le serveur lit sa clé avec `--master-key-file`, mettez `master.key` à ce chemin. Avec Docker, [deploy/README.md](../../deploy/README.md#backing-up) donne les commandes qui remplissent un volume vide depuis une sauvegarde.

Le serveur restauré garde ses clés d’appareil : les ordinateurs continuent de marcher. Le jeton d’administration est celui qui était valable au moment de la sauvegarde ; `poolgate admin-token` en émet un nouveau si besoin.

**Ne faites jamais tourner deux serveurs sur des copies des mêmes données.** Tous deux utiliseraient et renouvelleraient les mêmes connexions, et chaque renouvellement déconnecterait l’autre serveur. Une copie ne sert qu’à restaurer.

### 11.5 Mettre à jour

Sauvegardez d’abord. Une nouvelle version peut mettre à jour le schéma de la base, et une version plus ancienne ne peut plus l’ouvrir ensuite.

Avec Docker et `POOLGATE_VERSION=latest` dans `.env` :

```sh
docker compose pull
docker compose up -d
```

Avec une version fixée, changez d’abord `POOLGATE_VERSION` dans `.env` (par exemple `0.2.0`), puis lancez les deux mêmes commandes. [deploy/README.md](../../deploy/README.md#upgrading) couvre les recettes avec un proxy.

Avec le programme, lancez `poolgate update` :

```sh
poolgate update
```

La commande demande à GitHub quelle est la dernière version, télécharge l’archive qui convient à l’ordinateur, la vérifie avec sa somme SHA-256 publiée, vérifie que le nouveau programme démarre, puis le met à la place de celui que vous avez lancé. En cas d’échec, le programme installé reste tel qu’il était. `poolgate update --check` dit seulement s’il existe une version plus récente.

La commande remplace la copie depuis laquelle elle est lancée. Si le serveur fait tourner une copie rangée ailleurs, comme le service de la section [2.3](#23-le-faire-tourner-comme-service-linux-systemd), lancez cette copie-là, puis redémarrez le service :

```sh
sudo /usr/local/bin/poolgate update
sudo systemctl restart poolgate
```

Sinon, arrêtez `poolgate serve` et relancez-le : un serveur en marche garde l’ancienne version jusque-là.

`poolgate update` n’installe que la dernière version, ne passe par aucun proxy, et refuse de tourner dans un conteneur ou sur un programme compilé depuis les sources. Dans ces cas, ou pour une version précise, relancez le script d’installation :

```sh
curl -fsSL https://github.com/Djomobil/poolgate/releases/latest/download/install.sh | sh
```

Sous Windows, dans PowerShell :

```powershell
irm https://github.com/Djomobil/poolgate/releases/latest/download/install.ps1 | iex
```

Pour une version précise plutôt que la dernière, donnez `POOLGATE_INSTALL_VERSION` au script :

```sh
curl -fsSL https://github.com/Djomobil/poolgate/releases/latest/download/install.sh | POOLGATE_INSTALL_VERSION=0.2.0 sh
```

En PowerShell, `$env:POOLGATE_INSTALL_VERSION = "0.2.0"` avant la ligne `irm`.

Si le serveur fait tourner une copie rangée ailleurs, comme le service de la section [2.3](#23-le-faire-tourner-comme-service-linux-systemd), recopiez-y le nouveau programme et redémarrez le service :

```sh
sudo install -m 755 ~/.local/bin/poolgate /usr/local/bin/poolgate
sudo systemctl restart poolgate
```

Quand une nouvelle version met à jour le schéma, elle copie d’abord la base d’avant dans `poolgate.db.v<N>.bak`, `<N>` étant l’ancienne version du schéma, et écrit dans le journal `the database schema was upgraded; the database as it was before is kept in the backup file`. Pour revenir à la version précédente, arrêtez le serveur, restaurez votre sauvegarde (ou renommez ce fichier en `poolgate.db` après avoir écarté la nouvelle), et lancez la version précédente. Supprimez le fichier `.bak` quand vous n’en avez plus besoin : il contient les mêmes secrets que la base.

Une base écrite par une version plus récente que celle qui tourne l’arrête au démarrage avec `database schema version N is not one this build knows (latest M)`.

Mettez aussi à jour les ordinateurs : chacun fait tourner le même programme `poolgate` pour ses commandes. Un ordinateur et le serveur peuvent avoir des versions différentes ; les notes de version disent quand l’un a besoin de l’autre.

### 11.6 Vérifier que le serveur tourne

`poolgate healthcheck` demande `GET /api/health` à l’écoute d’administration et sort avec le code 0, sans rien afficher, si le serveur répond 200 en moins de 3 secondes. Sinon il sort avec le code 1 et affiche une ligne, par exemple `poolgate healthcheck: could not connect to http://127.0.0.1:8081/api/health`.

```sh
poolgate healthcheck
```

Sans `--url`, il interroge `http://127.0.0.1:<port>`, le port de `POOLGATE_ADMIN_LISTEN` (8081 si la variable n’est pas définie) ; quand `POOLGATE_ADMIN_LISTEN` nomme une adresse précise, c’est cette adresse. Pour un autre serveur :

```sh
poolgate healthcheck --url http://192.168.1.10:8081
```

L’image de conteneur le lance toutes les 30 secondes comme vérification de santé Docker ; `docker compose ps` en montre le résultat. `GET /api/health` dit que le serveur tourne, pas que les comptes sont utilisables : les pages « Vue d’ensemble » et « Comptes » le montrent.

### 11.7 Exporter l’historique

L’historique garde une ligne par requête, 90 jours par défaut (« Conservation de l’historique » ; `0` garde tout), sans prompt ni réponse.

Dans l’interface, la page « Requêtes » a un bouton « Exporter » (Export) : choisissez le format, CSV ou JSON, et si vous voulez une période avec les champs « Du (facultatif) » (From (optional)) et « Au (facultatif) » (To (optional)).

Pour un script, avec l’API d’administration :

```sh
curl -fsS -H "Authorization: Bearer $POOLGATE_ADMIN_TOKEN" "http://192.168.1.10:8081/api/requests/export?format=csv" -o requests.csv
```

- `format` vaut `csv` ou `json`.
- `from` et `to` sont des heures en millisecondes Unix ; l’export contient les lignes telles que `from <= heure < to`, la plus ancienne en premier. Sans `from`, il part de la plus ancienne ligne ; sans `to`, il s’arrête maintenant (ou au début de la plus ancienne requête encore en cours, si c’est plus tôt). L’en-tête `x-poolgate-export-to` de la réponse donne le `to` utilisé : passez-le comme `from` suivant pour exporter la suite, sans trou ni doublon.
- Le CSV a une ligne d’en-tête et des lignes terminées par CRLF. Une cellule qui commence par `=`, `+`, `-`, `@`, une tabulation ou un retour chariot reçoit un `'` devant, pour qu’un tableur ne la prenne pas pour une formule. La liste des colonnes est dans [operations.md](../operations.md#exporting-the-request-ledger).
- Le JSON est un tableau des mêmes lignes que donne `GET /api/requests`.

### 11.8 Déménager le serveur

Pour passer poolgate sur une autre machine en gardant ses comptes et ses clés :

1. Sur l’ancien serveur, faites une sauvegarde (section [11.3](#113-sauvegarder)).
2. Arrêtez l’ancien serveur, et assurez-vous qu’il ne redémarre pas (politique de redémarrage d’un conteneur, service). À partir de maintenant, un seul serveur peut tourner sur ces données.
3. Copiez le dossier de sauvegarde sur la nouvelle machine par un canal de confiance (`scp`, une clé USB) : il contient chaque connexion.
4. Restaurez-le sur la nouvelle machine (section [11.4](#114-restaurer)) et démarrez le serveur.
5. Ouvrez l’interface web de la nouvelle machine. Dans « Réglages », mettez l’« Adresse publique » à l’adresse que les ordinateurs utilisent pour joindre le nouveau serveur, par exemple `https://gateway.example.org`. L’adresse publique enregistrée l’emporte sur `--public-url` : une valeur venue de l’ancien serveur donnerait l’ancienne adresse.
6. Sur chaque ordinateur, pointez l’installation vers la nouvelle adresse. Les clés sont les mêmes, aucune nouvelle clé n’est nécessaire :

   ```sh
   poolgate setup --address https://gateway.example.org
   ```

   La commande vérifie que le serveur y connaît la clé, puis met la nouvelle adresse en premier à la place de l’ancienne. Les autres adresses de l’ordinateur restent ; `poolgate setup --list-addresses` les montre, et `--remove-address` retire celle qui visait l’ancien serveur.
7. Supprimez l’ancien dossier de données et les copies de sauvegarde inutiles : elles contiennent les connexions.

Si le nouveau serveur garde l’ancienne adresse (même adresse IP, ou un nom que vous déplacez), les ordinateurs n’ont rien à faire.

### 11.9 Arrêter le serveur

Ctrl+C, ou SIGTERM sous Linux et macOS (`docker compose stop` l’envoie), arrête le serveur. Il affiche `stopping: letting requests in flight finish` et laisse 30 secondes aux requêtes en cours. Les fichiers Compose laissent 40 secondes au conteneur avant que Docker l’arrête de force.

Référence complète : [operations.md](../operations.md).

---

## 12. Messages et leur sens

Les messages sont cités tels que le programme les affiche, en anglais, regroupés selon l’endroit où vous les voyez. Cherchez dans la page le début du message que vous avez (Ctrl+F). Les parties entre chevrons, comme `<pools>`, changent d’un cas à l’autre.

**Premier réflexe.** Sur l’ordinateur, lancez `poolgate doctor` (section [6.9](#69-vérifier-avec-poolgate-doctor)). Sur le serveur, ouvrez l’interface web : la page « Comptes » montre l’état de chaque compte, et la page « Requêtes » chaque requête avec le compte qui l’a servie et l’erreur éventuelle.

### 12.1 Dans Claude Code ou le Codex CLI

Ces réponses viennent de l’écoute des appareils. Claude Code les montre comme une erreur d’API, le Codex CLI comme une requête échouée. Tout message écrit par poolgate commence par `poolgate: ` ; une réponse sans ce préfixe vient du fournisseur et est transmise telle quelle.

| Message | Code HTTP | Cause et remède |
|---|---|---|
| `poolgate: unknown or disabled device key` | 400 | La clé de l’adresse est inconnue, désactivée, supprimée, ou son secret a été renouvelé. Vérifiez la clé page « Clés » ; si elle a été renouvelée ou supprimée, refaites `poolgate setup --url "..."` avec la nouvelle adresse, ou `poolgate setup --server`. Une clé fausse compte pour le blocage de l’adresse ; le bon secret d’une clé désactivée, non |
| `poolgate: this device key is not accepted from this address` | 403 | La clé a des « Sources autorisées » et l’adresse de l’ordinateur n’en fait pas partie. Ajoutez-la, ou videz la liste. Derrière un proxy, l’adresse vue peut être celle du proxy (section [10.5](#105-proxys-inverses-et-proxys-de-confiance)) |
| `poolgate: too many failed authentications from this address; try again later` | 429 | Dix échecs d’authentification depuis cette adresse en 60 secondes : elle est refusée 60 secondes, même avec une clé valable. Attendez, puis corrigez la clé sur l’ordinateur. Si plusieurs ordinateurs passent par un même proxy, déclarez-le avec `--trusted-proxy` |
| `poolgate: no such route` | 404 | Le chemin après `/d/<clé>/` n’est pas servi. L’adresse de la clé se termine par la clé, sans rien derrière ; celle du Codex CLI y ajoute `/backend-api/codex`. Entre la clé et ce chemin, seul un pool est accepté, `/pool/<nom>/`, avec un nom de 1 à 32 caractères parmi `a` à `z`, `0` à `9`, `-` et `_` : pour un lancement avec un pool, utilisez `poolgate --pool <nom>`, qui construit l’adresse. Un serveur plus ancien que poolgate 0.3.0 répond ceci à tout chemin avec un pool |
| `poolgate: this device key's route does not include the pool "<name>"` | 403 | La requête nomme un pool (`/d/<clé>/pool/<nom>/...`, comme l’écrit `poolgate --pool`) qui n’est pas dans la route de la clé, ou dont le nom est mal orthographié. Rien n’a été envoyé à un compte, et ce refus ne compte pas pour le blocage. Ajoutez le pool à la route de la clé page « Clés », ou lancez le client avec un pool de sa route (section [5.4](#54-un-pool-pour-un-lancement)) |
| `poolgate: too many requests in flight for this key` | 429 | La clé a déjà autant de requêtes en cours que permis (64 par défaut, ou ses « Requêtes simultanées »). Relevez la limite de la clé, ou `--key-in-flight` |
| `poolgate: this device key is limited to N requests per minute` | 429 | La limite « Requêtes par minute » de la clé est atteinte. Attendez le délai de `Retry-After`, ou relevez la limite |
| `poolgate: this device key has used its N tokens for today; the count starts again at 00:00 UTC` | 429 | La limite « Tokens par jour » est atteinte. Attendez 00:00 UTC, ou relevez la limite |
| `poolgate: too many large requests at once` | 503 | Les corps de requêtes reçus en même temps remplissent déjà 256 MiB, et aucune place ne s’est libérée en 10 secondes. Renvoyez la requête |
| `poolgate: the request body did not arrive in time` | 408 | Le corps s’est interrompu plus de 60 secondes, ou a mis plus de 10 minutes en tout : réseau lent ou coupé sur le chemin |
| `poolgate: request body is larger than 64 MiB` | 413 | Requête trop grosse. Commencez une nouvelle conversation, ou compactez celle-ci |
| `poolgate: request body could not be read` | 400 | La connexion s’est coupée pendant l’envoi. Réessayez |
| `poolgate: no signed-in Claude account in pools [<pools>]` | 503 | Aucun compte de la route ne peut servir ce type de requête : tous les comptes Claude de ces pools sont déconnectés ou désactivés, ou il n’y en a pas. `ChatGPT` remplace `Claude` pour une requête du Codex CLI. Reconnectez ou ajoutez un compte. Si le message continue par `; Claude accounts are signed in in pools [<others>]: add one of them to this device key's route`, des comptes existent dans des pools que la clé n’utilise pas : ajoutez un de ces pools à sa route. Pour un lancement avec un pool (`poolgate --pool <nom>`), le message ne nomme que ce pool et ne continue jamais par d’autres pools : connectez un compte de ce pool, ou donnez ce pool à un compte connecté. La vérification du lanceur ne voit pas ce cas, car elle ne regarde que la route |
| `poolgate: every account of pools [<pools>] is out of quota; the first one is back at <time>` | 429 | Chaque compte de la route a atteint une limite de son abonnement ; l’heure (UTC) est celle du premier retour. Sans heure, aucun compte n’a dit quand il revient. Attendez, ajoutez un compte à la route, ou autorisez un compte payant pour la clé. Pour un lancement avec un pool, `<pools>` ne contient que ce pool, et aucun compte hors de lui n’est essayé : attendez, ajoutez un compte à ce pool, ou lancez le client sans `--pool` |
| `poolgate: daily spend limit reached (account)` | 429 | Seuls des comptes payants pouvaient servir, et ils ont atteint leur « Plafond quotidien ». Avec `(key)`, c’est le « Plafond quotidien de la clé ». Tous deux repartent à 00:00 UTC |
| `poolgate: the upstream refused every account tried in pools [<pools>]` | 502 | Le fournisseur a refusé chaque compte essayé : connexion refusée, compte suspendu ou à vérifier, clé API refusée ou sans crédit. La page « Comptes » montre l’état de chaque compte et la réponse du fournisseur |
| `poolgate: no account could be reached (<reason>)` | 502 | poolgate n’a obtenu aucune réponse du fournisseur : pas d’accès à internet, problème DNS ou TLS, ou fournisseur en panne. La raison dit lequel |
| `The '<model>' model is not supported when using Codex with a ChatGPT account.` | 400 | Réponse du fournisseur, transmise : l’offre d’aucun compte ChatGPT essayé ne comprend ce modèle. Choisissez un autre modèle, ou ajoutez un compte dont l’offre le comprend |

Quand l’heure de retour est connue, poolgate envoie aussi un en-tête `Retry-After`, et pour Claude Code les en-têtes `anthropic-ratelimit-unified-*` qu’il lit pour afficher la fin de la limite.

Dans la colonne d’erreur de la page « Requêtes », `stream ended before message_stop` (Claude Code) et `stream ended before response.completed` (Codex CLI) veulent dire que le flux du fournisseur s’est arrêté avant sa fin ; `upstream stream broke`, que la connexion au fournisseur s’est rompue pendant la réponse ; `client disconnected`, que l’ordinateur a fermé la connexion le premier (Ctrl+C, changement de réseau). Renvoyez la requête.

### 12.2 Quand un ordinateur demande une clé

Les messages de `poolgate setup --server` commencent par `poolgate setup: ` et se terminent par `Nothing was written.`

| Message | Cause et remède |
|---|---|
| `key requests are closed on this server right now: ask its owner to click "Add a computer" on the Keys page of the poolgate web UI, which opens them for a few minutes, then run this command again.` | Le serveur n’accepte les demandes que pendant que vous les ouvrez. Page « Clés », cliquez sur « Ajouter un ordinateur », puis relancez la commande dans le délai choisi |
| `this server has key requests turned off: create a key in the poolgate web UI ("Keys" > "Create key") and run the command it shows, poolgate setup --url "...".` | Le réglage « Demandes de clé depuis les ordinateurs » vaut « Désactivées ». Créez la clé à la main (« Clés », « Créer une clé ») et lancez la commande affichée, ou changez le réglage |
| `too many key requests are waiting on this server: approve or refuse them in the poolgate web UI, or wait a few minutes for them to expire, then try again.` | 8 demandes attendent déjà, ou 3 depuis cette adresse. Approuvez ou refusez-les, ou attendez qu’elles expirent (10 minutes) |
| `the key request was refused in the poolgate web UI.` | Quelqu’un a cliqué sur « Refuser ». Relancez la commande pour envoyer une nouvelle demande |
| ``the key request expired before it was approved (a server restart also forgets it); run `poolgate setup` again to send a new one.`` | Personne n’a approuvé dans les 10 minutes, ou le serveur a redémarré entre-temps. Relancez `poolgate setup` |
| `this server does not know key requests (its poolgate is older than this one): create a key in the poolgate web UI and pass the device URL it shows with --url.` | Le serveur a une version plus ancienne. Créez une clé à la main et utilisez `--url`, ou mettez le serveur à jour |
| `the server's answer cannot be read; is this the address of a poolgate server's device listener?` | L’adresse ne répond pas comme l’écoute des appareils de poolgate : souvent le port de l’interface web (8081) à la place de celui des appareils (8080), ou un autre service sur ce port |
| `the server cannot be reached (<reason>) while waiting for the approval.` | Le serveur s’est arrêté ou le réseau est coupé pendant l’attente |

**Le code ne correspond pas.** L’interface montre un code à côté de chaque demande, et l’ordinateur affiche `The code shown there must be:  <code>`. S’ils diffèrent, la demande que vous regardez vient d’un autre ordinateur : cliquez sur « Refuser ».

### 12.3 Dans les commandes de l’ordinateur

| Message | Cause et remède |
|---|---|
| ``poolgate: no device URL: run `poolgate setup` first, or set POOLGATE_URL`` | `poolgate claude`, `codex` ou `run` n’a trouvé aucun fichier client. Lancez `poolgate setup` |
| `POOLGATE_URL is not a valid device URL: <why>` | La variable `POOLGATE_URL` est définie mais n’a pas la forme `http://<serveur>:8080/d/<clé>`. Corrigez-la ou supprimez-la : elle l’emporte sur le fichier client |
| `poolgate: no poolgate server answered:` | Suivi d’une ligne par adresse avec sa réponse : aucune adresse n’a répondu, chacune ayant eu 2 secondes au plus. `the server cannot be reached: ...` : serveur arrêté, ou ordinateur hors du réseau qui le joint (réseau local, VPN). `this is the address of the poolgate web UI ...` : l’adresse vise le port 8081. `the server answered HTTP <n>` : autre chose répond à cette adresse, par exemple un proxy sans route vers poolgate (502). `something answers HTTP 200 there, but not as poolgate does ...` : un autre serveur web, ou la page de connexion d’un réseau d’hôtel ou de café, répond à cette adresse ; connectez-vous à ce réseau ou utilisez une autre adresse. Démarrez le serveur ou rejoignez son réseau ; `poolgate setup --add-address` ajoute une autre adresse du même serveur. Pour un lancement avec un pool, le message se termine par `a launch with a pool never falls back to this computer's own sign-in.`, quel que soit `--if-down` : démarrez le serveur, rejoignez son réseau, ou lancez le client sans `--pool` |
| `poolgate: no poolgate server answered (<addresses>); Claude Code starts on this computer's own sign-in` | Avec `--if-down direct` : aucune adresse n’a répondu, et le client démarre sans poolgate, avec la connexion de l’ordinateur, qui doit exister |
| `poolgate: <address>: the server does not know this key or it is disabled` | Une adresse a répondu, et son serveur ne connaît pas la clé. Les lanceurs s’arrêtent aussitôt, sans autre adresse ni connexion directe. Remède : comme pour `unknown or disabled device key` |
| `poolgate: <address>: the server refuses this key from here (HTTP 403): ...` | Le serveur refuse la clé depuis l’adresse de cet ordinateur (sources autorisées, ou blocage). Les lanceurs essaient les autres adresses, mais ne passent jamais à la connexion directe après une telle réponse |
| `poolgate: using the poolgate server at <address>` | Pas une erreur : la première adresse n’a pas répondu et une autre, si. La prochaine fois, celle-ci est essayée en premier |
| `poolgate: --pool goes with claude, codex and run` | `--pool` a été donné devant une autre commande, par exemple `poolgate --pool redteam doctor`. Seuls les lanceurs le prennent : retirez-le de cette commande |
| `poolgate: --pool must name a pool of 1 to 32 characters: a to z, 0 to 9, - and _` | Le nom donné avec `--pool` ne respecte pas la règle des noms de pool. Le message nomme `POOLGATE_POOL` à la place de `--pool` quand le nom vient de cette variable. Rien n’a été contacté. Corrigez le nom, ou videz `POOLGATE_POOL`. Les noms de pool sont en minuscules : `redteam`, pas `RedTeam` |
| `poolgate: <address>: this device key's route does not include the pool "<name>"; add the pool to this key's route on the Keys screen of the poolgate web UI, with the edit button of the Route column` | Le serveur a répondu que la route de la clé ne contient pas ce pool, ou le nom est mal orthographié. Le client n’a pas été lancé. Page « Clés », ajoutez le pool à la route de la clé avec le bouton de modification de sa colonne « Route », ou vérifiez le nom page « Pools » |
| `poolgate: <address>: this poolgate server does not serve a pool chosen at launch: it must be upgraded` | Le serveur a répondu `poolgate: no such route` à la vérification du pool : sa version est plus ancienne que poolgate 0.3.0. Mettez le serveur à jour (section [11.5](#115-mettre-à-jour)), ou lancez le client sans `--pool` |
| `poolgate: <address>: asked about the pool "<name>", the server answered without naming it: nothing says this launch would be served by that pool alone` | La réponse à la vérification du pool est un « hello » de poolgate qui ne nomme pas le pool : ce qui a répondu n’a pas lu le pool dans l’adresse. Le client n’a pas été lancé, car ses requêtes pourraient alors être servies par toute la route de la clé. Cause habituelle : un reverse proxy qui réécrit le chemin entre l’ordinateur et le serveur ; il doit transmettre `/d/<clé>/pool/<nom>/...` tel quel |
| `poolgate: <address>: asked about the pool "<name>", <answer>` | L’adresse choisie pour le lancement a donné une autre réponse à la vérification du pool. `<answer>` est formulé comme dans `no poolgate server answered` ci-dessus, par exemple `the server answered HTTP 502`, ou `the server refuses this key from here (HTTP 403): ...`. Le client n’a pas été lancé. Corrigez la cause nommée, puis relancez |
| `poolgate: this launch uses the pool "<name>" only` | Pas une erreur : le lancement a reçu `--pool` ou `POOLGATE_POOL`, et chaque requête du client va aux seuls comptes de ce pool (section [5.4](#54-un-pool-pour-un-lancement)) |
| ``poolgate: `claude` (Claude Code) was not found on PATH`` | Claude Code n’est pas installé, ou pas dans le `PATH`. Installez-le, puis ouvrez un nouveau terminal. Même message avec `codex` pour `poolgate codex` |
| `poolgate run: <command> was not found` | La commande après `--` n’est pas dans le `PATH` |
| `poolgate: <settings.json> sets env.ANTHROPIC_BASE_URL ... and the arguments already hold --settings` | Le `settings.json` de Claude Code désigne une adresse que ce lancement n’utilise pas, et vos arguments contiennent déjà `--settings`, que `poolgate claude` utiliserait pour l’emporter. `to this computer's first poolgate address` : la première adresse n’a pas répondu ; retirez `--settings` des arguments, ou mettez `env.ANTHROPIC_BASE_URL` dans le fichier qu’ils désignent. Si la fin dit `this launch uses the pool "<name>" of the poolgate server at <address> instead`, le lancement a un pool (`--pool` ou `POOLGATE_POOL`), et son adresse n’est pas celle que `setup` a écrite : mêmes remèdes, ou lancez le client sans pool. `to another address` : retirez `--settings`, ou `env.ANTHROPIC_BASE_URL` de ce fichier. `cannot be read with certainty` : le fichier ne se lit pas en JSON ; retirez `--settings`, ou corrigez-le |
| `poolgate setup: nothing was written: add --yes to apply without a terminal` | `setup` tourne sans terminal et ne peut pas demander confirmation. Ajoutez `--yes`, après un `--dry-run` si vous voulez voir les changements |
| `poolgate setup: no device URL: pass --url "http://<server>:8080/d/<key>" ...` | `setup` tourne sans terminal et sans adresse. Donnez `--url`, ou `--server http://<serveur>:8080` pour une demande de clé, et `--yes` |
| `... is an http:// address of a host that is not on this machine or a private network: the device key, which travels in the URL, would cross the network in clear ...` | L’adresse est en `http://` vers une machine publique : la clé passerait en clair. Utilisez l’adresse `https://` d’un proxy inverse, ou `--insecure-http` si tout le réseau sur le chemin est à vous |
| `poolgate setup: <address>: the server cannot be reached: <why>. Nothing was written.` | `setup` vérifie que le serveur connaît la clé avant d’écrire, pendant 5 secondes. Démarrez le serveur ou rejoignez son réseau, ou passez `--offline` |
| `poolgate setup: the server at <address> does not know this computer's key, or it is disabled there ...` | La clé du fichier client, ou de `--url`, est inconnue de ce serveur. Demandez-en une avec `poolgate setup --server <adresse>` ; dans un terminal, `setup` propose d’envoyer la demande lui-même |
| `this is the address of the poolgate web UI (the admin listener); devices use the server's device listener, port 8080 by default` | L’adresse est celle de l’interface web. Utilisez celle des appareils |
| `This answer cannot be used: <reason>.` | Une réponse aux questions de `setup` est refusée ; la raison ne répète pas ce que vous avez tapé, et la question est reposée. Après trois mauvaises réponses : `no valid device URL was given (3 wrong answers). Nothing was written.` |
| `poolgate setup: --remove-address names <address>, the address this setup uses first.` | La même commande met cette adresse en premier (`--address` ou `--url`) et la retire. Choisissez l’un ou l’autre |
| `poolgate setup: --remove-address names <address>, the only address left ...` | Un fichier client garde au moins une adresse. Pour retirer poolgate de l’ordinateur, utilisez `poolgate setup --undo` |
| `poolgate setup: <address> is not one of this computer's addresses ...` | `poolgate setup --list-addresses` les liste |
| `Claude Code: not installed, skipped` | Pas une erreur : Claude Code n’est pas dans le `PATH`, ses réglages sont laissés tels quels. De même `Codex CLI: not installed, skipped`. Installez le client, puis relancez `poolgate setup` |
| `<file>: changed since setup; remove only what setup added` | De `poolgate setup --undo` : le fichier a été modifié après `setup`. Seul ce que `setup` avait ajouté est retiré ; la copie d’avant reste à côté, `<fichier>.poolgate-bak` |
| `Nothing to undo: there is no client file at <path>.` | `setup` n’a jamais tourné avec ce dossier client, ou `--undo` a déjà été lancé |

### 12.4 Avertissements de poolgate doctor

| Ligne | Sens et remède |
|---|---|
| `env.ANTHROPIC_API_KEY is set in <settings.json>; Claude Code may use it instead of poolgate` | Même chose avec `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_USE_BEDROCK` ou `CLAUDE_CODE_USE_VERTEX`. Retirez-le des réglages de Claude Code s’il doit passer par poolgate |
| `<settings.json> does not set env.ANTHROPIC_BASE_URL` | `setup` n’a pas configuré Claude Code, ou la ligne a été retirée. `poolgate claude` marche toujours ; `claude` seul n’utilise pas poolgate. Lancez `poolgate setup` |
| `<config.toml> has no poolgate provider block` | Même chose pour le Codex CLI ; `poolgate codex` marche toujours |
| `<config.toml> holds a poolgate provider block for <address>, not this device URL` | Le bloc vise une ancienne adresse. Relancez `poolgate setup` |
| `<config.toml> does not select the poolgate provider at the top level` | `codex` seul n’utilise pas poolgate. Relancez `poolgate setup` |
| ``<config.toml> selects the profile `<name>`, whose model_provider `<provider>` Codex uses over the top-level one`` | Le profil actif du Codex CLI choisit un autre fournisseur. Changez de profil, ou utilisez `poolgate codex` |
| `a proxy variable is set and NO_PROXY does not cover <host>` | `poolgate claude` et `poolgate codex` l’ajoutent pour le client qu’ils lancent ; un client lancé autrement envoie ses requêtes au proxy |
| `POOLGATE_URL is set: the launchers use its address alone, without a check or a fallback` | Information. Supprimez `POOLGATE_URL` pour utiliser le fichier client |

### 12.5 Dans poolgate login

Les erreurs s’affichent sous la forme `Error: <message>`.

| Message | Cause et remède |
|---|---|
| `no admin token: pass --token-file or set POOLGATE_ADMIN_TOKEN` | Donnez le jeton dans un fichier, ou dans la variable |
| `the server refused the admin token` | Le jeton est faux, ou `poolgate admin-token` l’a remplacé. Émettez-en un nouveau (section [3](#3-linterface-web-et-le-jeton-dadministration)) |
| `--server must be an http:// or https:// address, e.g. http://192.168.1.10:8081` | Donnez l’adresse de base de l’interface web |
| `... is an http:// address of a host that is not on this machine or a private network: the admin token would cross the network in clear ...` | Comme pour `setup` : utilisez `https://`, ou `--insecure-http` sur un réseau que vous maîtrisez |
| ``port 1455 is in use (a running `codex login` holds it)`` | Une connexion ChatGPT a besoin du port 1455 de cet ordinateur. Fermez `codex login`, ou ce qui tient le port |
| `no sign-in came back within 10 minutes` | Le navigateur n’a pas terminé la connexion. Relancez la commande |
| `the sign-in was refused: <reason>` | Le fournisseur ou le serveur a refusé la connexion ; la raison dit pourquoi |
| `the browser was signed in to account "<name>", not the one to sign in again ...` | Avec `--account`, connectez le navigateur au même compte qu’avant |
| `the server named no callback port: is it an older poolgate?` | Le serveur a une version plus ancienne. Mettez-le à jour, ou connectez le compte depuis l’interface web |

### 12.6 Dans l’interface web et l’API d’administration

L’API d’administration répond ses erreurs en JSON, `{"error":{"code":"<code>","message":"<message>"}}`, et l’interface affiche le message.

| Code et message | Cause et remède |
|---|---|
| 401 `unauthorized` | Le jeton manque ou est faux ; un mauvais jeton compte pour le blocage de votre adresse. Émettez-en un nouveau avec `poolgate admin-token` s’il est perdu |
| 429 `rate_limited` : `too many failed authentications from this address; try again later` | Dix mauvais jetons depuis votre adresse en 60 secondes. Attendez le délai de `Retry-After` |
| 404 `device requests go to the device listener` | Une adresse d’appareil a été donnée avec le port d’administration (8081) ; les ordinateurs utilisent celui des appareils (8080) |
| 404 `no such API route` | Le chemin n’est pas une route de l’API d’administration |
| 400 `invalid_request` : `<field>: <reason>` | Une valeur sort de ce que permet le réglage, par exemple `switch_threshold: must be between 0.5 and 1.0` ou `allowed_sources: entry 2 repeats an earlier range` |
| 400 `api_key: the provider refused this key` | À l’ajout d’une clé OpenRouter, OpenRouter a répondu 401. L’interface dit « Le fournisseur a refusé cette clé : vérifiez-la. » (The provider rejected this key. Check it.) Vérifiez la clé et son fournisseur |
| 409 `key requests are turned off in the settings: choose "window" or "always" there first` | « Ajouter un ordinateur » demande que « Demandes de clé depuis les ordinateurs » vaille « Quand je les ouvre » ou « Toujours » |
| 500 `<what>; see the server log` | Erreur interne ; le journal du serveur donne le détail |

### 12.7 Au démarrage du serveur

`poolgate serve` s’arrête aussitôt et affiche `Error: <message>`.

| Message | Cause et remède |
|---|---|
| `POOLGATE_KEY_IN_FLIGHT must be a whole number from 1 to 1024` | Une valeur n’est pas un nombre entier dans sa plage ; le message nomme l’option ou la variable |
| `POOLGATE_LISTEN is not an address such as 127.0.0.1:8080` | Donnez `IP:port`, par exemple `0.0.0.0:8080`. De même pour `POOLGATE_ADMIN_LISTEN` |
| `the public URL (--public-url, POOLGATE_PUBLIC_URL) <reason>` | L’adresse doit commencer par `http://` ou `https://`, nommer une machine, et n’avoir ni identifiant, ni mot de passe, ni `?`, ni `#`. De même pour l’adresse d’administration |
| `--trusted-proxy (occurrence N) is not an IPv4 or IPv6 address followed by an optional /prefix, such as 10.0.0.0/8` | Corrigez la plage ; `POOLGATE_TRUSTED_PROXIES (entry N)` pour la variable |
| `binding the device listener on <addr>` | Le port est pris, ou l’adresse n’est pas une de cette machine. De même pour l’écoute d’administration ; chaque écoute a besoin de son propre port |
| `<dir> holds a database but no master.key: the stored credentials cannot be opened without the key that sealed them ...` | La clé maîtresse a été perdue ou oubliée. Remettez ce `master.key`, ou donnez `--master-key-file`. Sans elle, les connexions et clés API enregistrées sont illisibles : repartez d’un dossier de données vide |
| `the master key <path> does not match the database in <dir> ...` | Le fichier de clé appartient à une autre base. Utilisez la clé avec laquelle cette base a été créée ; une sauvegarde la garde à côté de sa `poolgate.db` |
| `<dir> holds a database but its master key file <path> (--master-key-file) does not exist ...` | Le fichier de clé manque à ce chemin. Remettez-le |
| `<in dir> and <path> (--master-key-file) both exist and hold different master keys ...` | Gardez la bonne au chemin de `--master-key-file` et écartez l’autre |
| `<path> (--master-key-file) does not exist, but <data dir>/master.key does ...` | Déplacez `master.key` au chemin donné, ou lancez sans `--master-key-file` |
| `database schema version N is not one this build knows (latest M)` | La base a été écrite par une version plus récente. Lancez cette version, ou restaurez une sauvegarde prise avec celle-ci |
| `this data directory belongs to the upstream <name>, not <name>: use another --data-dir ...` | Un dossier de données d’une version de développement avec le faux fournisseur de test ; les vrais comptes ne le partagent jamais |

### 12.8 Dans les commandes d’entretien

| Message | Cause et remède |
|---|---|
| ``no poolgate database in <dir>: start `poolgate serve` with this --data-dir first`` | De `admin-token` : mauvais `--data-dir`. Dans un conteneur, lancez la commande à l’intérieur (section [3](#3-linterface-web-et-le-jeton-dadministration)) |
| `no poolgate database in <dir>: give the server's data folder with --data-dir` | De `backup` : mauvais `--data-dir` |
| `<dir> holds a database but no master.key: a backup without the key that sealed the sign-ins could not be used` | `backup` refuse de copier une base sans sa clé. Donnez `--master-key-file` si le serveur la lit ailleurs |
| `<folder> already exists: a backup never writes into an existing folder` | Deux sauvegardes dans la même seconde. Relancez |
| `poolgate healthcheck: <url> answered <status>` | Autre chose que l’écoute d’administration répond, ou le serveur est en échec |
| `poolgate healthcheck: <url> gave no answer within 3 s` | Le serveur est bloqué ou surchargé |
| `poolgate healthcheck: could not connect to <url>` | Le serveur ne tourne pas, ou écoute ailleurs. Donnez `--url` |
| `poolgate healthcheck: --url must be the admin base URL, such as http://127.0.0.1:8081` | Donnez une adresse `http://` ou `https://` avec une machine, comme `http://192.168.1.10:8081` ; `/api/health` est ajouté à son chemin |

### 12.9 Dans le journal du serveur

Le serveur écrit son journal sur la sortie d’erreur (`docker compose logs poolgate` dans un conteneur). Aucune de ces lignes n’arrête le serveur.

| Ligne | Sens |
|---|---|
| `authentication failed` | Une mauvaise clé d’appareil ou un mauvais jeton, avec l’écoute (`listener`) et l’adresse (`source`). Beaucoup de ces lignes depuis une adresse inconnue : quelqu’un essaie de deviner |
| `authentication failed; the source is locked out` | L’adresse a atteint le seuil de blocage |
| `request refused: the source is locked out after repeated failed authentications` | Une requête depuis une adresse bloquée |
| `a device key was presented from outside its allowed sources` | Une clé valable depuis une adresse hors de ses sources autorisées. Si l’adresse n’est pas à vous, la clé a fui : renouvelez-la |
| `authentication failures came from more sources than the log takes; lines about them were held back` | Beaucoup d’adresses ont échoué en même temps ; certaines lignes ont été omises |
| `connection closed at once: too many open connections` | `--max-connections` ou `--connections-per-source` est atteint |
| `a request carries X-Forwarded-For from a peer that is not a trusted proxy: ...` | Un proxy inverse est devant poolgate sans être déclaré. Si l’adresse nommée est celle de votre proxy, donnez-la à `--trusted-proxy` |
| `account out of quota, rotating` | Normal : un compte a atteint une limite et le suivant prend le relais |
| `API-key account out of credit, failing over` | Un compte payant a répondu 402. Ajoutez du crédit chez son fournisseur |
| `API-key account over a budget, failing over` | Le fournisseur d’un compte payant l’a refusé pour un budget ou une limite fixés chez lui. Il est écarté jusqu’à 00:00 UTC |
| `upstream refused a fresh token, failing over` | Une connexion renouvelée a été refusée aussi. Si cela se répète, reconnectez le compte |
| `quota probe refused by the upstream`, `quota probe failed` | Une lecture de quota a échoué ; le compte sert toujours |
| `a request found no signed-in account of its provider in its key's route, while some are signed in in other pools ...` | Voir `no signed-in Claude account in pools` à la section [12.1](#121-dans-claude-code-ou-le-codex-cli) |
| `device request to a path poolgate does not serve` | Une clé valable a demandé un chemin que poolgate ne sert pas (404) ; la ligne donne la méthode et le chemin, jamais la clé. Souvent un client plus ancien ou plus récent |
| `a device key keeps asking for paths poolgate does not serve; the next ones within the minute are answered without a log line` | Plus de 10 telles requêtes d’une même clé en une minute : un client en boucle, ou une clé divulguée. Vérifiez la clé nommée par `key_id` |

Référence complète : [troubleshooting.md](../troubleshooting.md).

---

## 13. Pages de référence en anglais

| Page | Contenu |
|---|---|
| [README.md](../../README.md) | la présentation du projet |
| [getting-started.md](../getting-started.md) | de zéro à une première requête |
| [clients.md](../clients.md) | les commandes de l’ordinateur |
| [accounts-and-pools.md](../accounts-and-pools.md) | comptes, pools, routes, répartition, quotas, comptes payants |
| [configuration.md](../configuration.md) | chaque commande, option, variable, réglage et limite, avec sa valeur par défaut |
| [security.md](../security.md) | ce qui protège quoi, publication sur internet, proxys, limites, journaux |
| [operations.md](../operations.md) | jeton, clé maîtresse, sauvegarde, restauration, mise à jour, export, déménagement |
| [troubleshooting.md](../troubleshooting.md) | chaque message, avec sa cause et son remède |
| [faq.md](../faq.md) | réponses courtes aux questions fréquentes |
| [deploy/README.md](../../deploy/README.md) | les recettes de déploiement : réseau local, VPN maillé, proxy inverse, tunnel |

poolgate est distribué sous licence MIT ou Apache 2.0, à votre choix. Pour proposer une modification, voir [CONTRIBUTING.md](../../CONTRIBUTING.md).
