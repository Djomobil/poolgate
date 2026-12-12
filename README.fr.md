# poolgate

poolgate est une passerelle auto-hébergée pour Claude Code et le Codex CLI : elle met en commun
vos abonnements Claude et ChatGPT, avec une clé par ordinateur. C’est un seul programme écrit
en Rust, publié aussi en image Docker, que vous faites tourner sur une machine à vous : il
répartit les sessions de vos ordinateurs sur vos comptes et note l’usage de chaque ordinateur.

Cette page est un résumé. Le guide complet en français est
[docs/fr/guide.md](docs/fr/guide.md). La page d’accueil complète est en anglais :
[README.md](README.md).

## Pour qui, et pour qui ce n’est pas fait

poolgate s’adresse à une personne qui a plusieurs ordinateurs et un ou plusieurs abonnements.
Elle ajoute chaque compte une seule fois, sur le serveur. Elle continue à travailler quand un
compte n’a plus de quota, parce qu’un autre prend le relais. Elle voit ce que chaque
ordinateur a consommé.

Il n’est pas fait pour un groupe de personnes qui veut partager un abonnement. Il n’est pas
fait non plus pour une équipe qui paie au jeton et veut plusieurs fournisseurs de modèles
derrière une seule API : une passerelle d’API fait ce travail.

> [!IMPORTANT]
> Trois choses à savoir avant de compter dessus :
>
> - **Ce n’est pas un produit officiel.** poolgate n’est ni affilié à Anthropic ou à OpenAI,
>   ni approuvé, ni pris en charge par eux. Les noms de leurs produits ne figurent ici que
>   pour dire avec quoi la passerelle fonctionne.
> - **Rien ne garantit que cet usage reste accepté.** Un abonnement est prévu pour le client
>   de son fournisseur. Les points d’accès auxquels poolgate transmet les requêtes ne sont pas
>   des API publiques prévues pour une passerelle tierce. Un fournisseur peut les changer ou
>   refuser cet usage à tout moment, et c’est le titulaire du compte qui en porte le risque.
> - **Il est fait pour un seul propriétaire.** poolgate sert les comptes d’une personne à ses
>   propres ordinateurs. Partager un abonnement entre plusieurs personnes sort des conditions
>   de l’abonnement.

## Ce qu’il fait

- **Trois types de comptes mis en commun.** Les abonnements Claude servent Claude Code. Les
  abonnements ChatGPT servent le Codex CLI. Des clés API payées au jeton (OpenRouter, ou un
  autre fournisseur qui parle l’API Messages d’Anthropic) peuvent aussi servir Claude Code,
  seulement pour les ordinateurs que vous autorisez et sous un plafond de dépense quotidien.
- **Une clé par ordinateur.** Elle fait partie de l’adresse qu’utilise l’ordinateur,
  `http://192.168.1.10:8080/d/<clé>`. Vous désactivez ou renouvelez la clé d’un ordinateur
  sans toucher aux autres. Une clé peut avoir ses propres limites : adresses d’où elle est
  acceptée, requêtes simultanées, requêtes par minute, tokens par jour.
- **Un compte choisi pour chaque session.** Chaque clé a une route, c’est-à-dire les pools de
  comptes qu’elle peut utiliser, dans l’ordre. Quatre modes de répartition (Regroupée,
  Équilibrée, Chacun son tour, Adaptative) décident où va une nouvelle session. Quand un
  compte atteint le seuil de bascule (95 % d’une fenêtre de quota par défaut), les nouvelles
  requêtes vont à un autre compte. Un lancement peut aussi rester sur un seul pool de la route,
  `poolgate --pool <nom> claude`.
- **Les quotas et l’usage.** L’interface web, en français et en anglais, montre les fenêtres
  de quota de chaque abonnement, et les requêtes, les tokens et la dépense par ordinateur,
  compte, modèle et pool.
- **Un historique des requêtes.** Une ligne par requête : heure, clé, compte, modèle, tokens,
  statut et durée. Aucun prompt ni aucune réponse n’est enregistré. Les lignes sont gardées
  90 jours par défaut et s’exportent en CSV ou en JSON.
- **La configuration des ordinateurs.** Le même programme contient les commandes pour les
  ordinateurs. `poolgate setup` dirige Claude Code et le Codex CLI vers la passerelle, et
  `poolgate setup --undo` remet leurs fichiers comme avant. `poolgate doctor` vérifie.
  `poolgate claude` et `poolgate codex` lancent le client par la passerelle en essayant chaque
  adresse enregistrée pour le serveur.

Ce qu’il ne fait pas :

- **Pas de TLS.** poolgate parle HTTP en clair. Hors d’un réseau de confiance, il lui faut un
  VPN ou un proxy inverse TLS devant lui.
- **Pas de traduction entre formats.** Une requête de Claude Code va à un abonnement Claude ou
  à une clé API, et une requête du Codex CLI va à un abonnement ChatGPT. poolgate n’est pas un
  point d’accès compatible OpenAI pour d’autres outils.
- **Pas de comptes d’utilisateurs.** Un seul jeton d’administration donne tous les droits.
- **Aucune ruse envers les clients.** Claude Code et le Codex CLI sont dirigés vers la
  passerelle par leurs propres réglages. Aucun client n’est modifié, et aucune manipulation
  de DNS ou de certificat ne fait passer la passerelle pour le service du fournisseur.

## Fonctionnement

```text
  vos ordinateurs                         votre serveur                 vos comptes

  portable                             +-------------------+
    Claude Code --- /d/<clé A>/... --->|                   |--> abonnement Claude 1
    Codex CLI   --- /d/<clé A>/... --->|     poolgate      |--> abonnement Claude 2
                                       |                   |--> abonnement ChatGPT
  fixe                                 | 8080 ordinateurs  |--> clé API (option, payante)
    Claude Code --- /d/<clé B>/... --->| 8081 interface    |
                                       +-------------------+
                                                ^
  votre navigateur --- jeton d’administration --+
```

Pour chaque requête, poolgate reconnaît la clé, choisit un compte, remplace l’identifiant de
connexion de la requête par celui de ce compte, transmet la requête au fournisseur du compte,
renvoie la réponse en continu et écrit une ligne dans l’historique. Avec l’identifiant de
connexion va l’identifiant du compte que la requête nomme : celui placé dans
`metadata.user_id` (sous sa forme JSON) pour un abonnement Claude, l’en-tête
`chatgpt-account-id` pour ChatGPT. Le
[guide](docs/fr/guide.md#1012-ce-que-poolgate-change-dans-une-requête) donne la liste complète
de ce que poolgate change dans une requête.

## Démarrage rapide avec Docker

Il faut une machine qui reste allumée, avec Docker Engine et le plugin Compose. Dans cette
page, son adresse sur votre réseau local est `192.168.1.10`.

**1. Démarrez le serveur.**

```sh
mkdir poolgate && cd poolgate
curl -fsSLO https://github.com/Djomobil/poolgate/releases/latest/download/docker-compose.yml
curl -fsSL -o .env https://github.com/Djomobil/poolgate/releases/latest/download/env.example
```

Dans `.env`, changez les deux lignes qui donnent l’adresse du serveur, puis démarrez :

```sh
POOLGATE_BIND=192.168.1.10
POOLGATE_PUBLIC_URL=http://192.168.1.10:8080
```

```sh
docker compose up -d
```

Cette installation convient à un réseau où vous faites confiance à chaque machine : le trafic
y passe en clair, et l’interface web y est joignable.

**2. Obtenez le jeton d’administration.** Cette commande en affiche un nouveau, une seule
fois :

```sh
docker compose exec poolgate /usr/local/bin/poolgate admin-token
```

Le premier jeton, que le premier démarrage a écrit dans le fichier `admin-token.txt` du volume
de données, cesse alors de fonctionner, et ce fichier est supprimé. Ouvrez
`http://192.168.1.10:8081/` dans un navigateur et collez le nouveau jeton.

**3. Ajoutez un compte.** Page **Comptes**, bouton **Ajouter un compte** : choisissez
« Claude (abonnement) » ou « ChatGPT / Codex (abonnement) » et connectez-vous dans l’onglet qui
s’ouvre. Revenez ensuite à l’interface, qui vous demande de coller ce que la dernière page
affiche : un code pour Claude, l’adresse complète de la page pour ChatGPT.

**4. Ajoutez un ordinateur.** Installez `poolgate` sur l’ordinateur (section suivante). Dans
l’interface, page **Clés**, cliquez sur **Ajouter un ordinateur** : le serveur accepte alors
les demandes de clé pendant 10 minutes par défaut (5 à 60 minutes au choix). Sur l’ordinateur :

```sh
poolgate setup --server http://192.168.1.10:8080
poolgate doctor
```

La première commande affiche un code court. Le même code apparaît dans l’interface, sous
« Demandes d’appareil » : vérifiez qu’ils sont identiques, puis cliquez sur **Approuver**. La
commande montre ensuite ce qu’elle va changer dans les fichiers de Claude Code et du Codex CLI
et demande confirmation. La seconde vérifie le résultat. Lancez ensuite `claude` ou `codex`
comme d’habitude. Les commandes de poolgate affichent leurs messages en anglais.

## Installer le programme

Le même programme, `poolgate`, sert de serveur et de commande sur les ordinateurs. Sous Linux
et macOS :

```sh
curl -fsSL https://github.com/Djomobil/poolgate/releases/latest/download/install.sh | sh
```

Sous Windows, dans PowerShell :

```powershell
irm https://github.com/Djomobil/poolgate/releases/latest/download/install.ps1 | iex
```

Chaque script télécharge l’archive qui convient à la machine, la vérifie avec sa somme SHA-256
publiée et l’installe pour l’utilisateur courant, sans droits d’administrateur. Plus tard, `poolgate update` met le programme à jour. Les
archives existent pour Linux (x86_64 et arm64), macOS (Apple silicon et Intel) et Windows (x64).

## L’exposer sans risque

- poolgate parle HTTP en clair, et la clé d’appareil fait partie de chaque adresse : qui voit
  le trafic peut réutiliser la clé. Ne publiez jamais les ports 8080 et 8081 tels quels sur
  internet.
- Pour vous en servir hors de chez vous, le plus sûr est un VPN maillé (Tailscale, par
  exemple), avec lequel rien n’écoute sur internet. L’autre voie est un proxy inverse TLS qui
  ne transmet que les chemins `/d/` et laisse le port d’administration privé.
- [deploy/README.md](deploy/README.md) (en anglais) donne une recette pour chaque cas et dit ce
  qu’un inconnu peut atteindre et quel risque demeure.

## Questions fréquentes

### Est-ce autorisé ?

Personne ne peut vous le promettre. poolgate n’est pas affilié à Anthropic ni à OpenAI, et les
points d’accès qu’il utilise ne sont pas des API publiques prévues pour une passerelle tierce.
Un fournisseur peut refuser cet usage à tout moment, et ce qu’il décide alors pour le compte
retombe sur son titulaire. Lisez les conditions de vos abonnements et décidez vous-même.

### Mon trafic passe-t-il par un tiers ?

Pas du fait de poolgate. Une requête va de votre ordinateur à votre serveur poolgate, puis
directement au fournisseur du compte qui la sert : Anthropic, OpenAI, ou le fournisseur de la
clé API que vous avez ajoutée. Le projet n’exploite aucun service, et le programme ne contacte
rien d’autre, sauf GitHub quand vous lancez `poolgate update`.

### Que se passe-t-il quand le serveur est arrêté ?

Lancés par `claude` ou `codex`, les clients ne peuvent plus se connecter tant que le serveur
n’est pas revenu. Lancés par `poolgate claude` ou `poolgate codex`, ils essaient chaque adresse
enregistrée pour le serveur, puis s’arrêtent en disant lesquelles. Après
`poolgate setup --if-down direct`, ils démarrent à la place le client avec la connexion propre
à l’ordinateur, qui parle directement à son fournisseur, sauf pour un lancement avec un pool
(`poolgate --pool`), qui s’arrête.

## Documentation, contributions, licence

Le guide en français, [docs/fr/guide.md](docs/fr/guide.md), couvre l’installation, les
comptes, les pools et les clés, la configuration des ordinateurs, les réglages, les comptes
payants, la sauvegarde et les messages d’erreur. Les pages de référence sont en anglais : leur
liste est dans [README.md](README.md#documentation).

[CONTRIBUTING.md](CONTRIBUTING.md) explique comment proposer une modification. Une faille de
sécurité se signale en privé : voir [SECURITY.md](SECURITY.md). Ne publiez jamais une clé
d’appareil ni un jeton d’administration dans un ticket.

poolgate est distribué sous licence MIT ou Apache 2.0, à votre choix :
[LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE).
