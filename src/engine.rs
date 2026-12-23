//! Moteur de copie et de déplacement : protocole JSON, analyse des sources,
//! travailleurs, points de pause/annulation et publication des fichiers.
//! Les modules voisins isolent le journal, la restauration et l’ordonnancement.
//! Les indices des entrées restent stables pour relier interface, transfert et journal.

use serde::{Deserialize, Serialize};
mod completion;
mod conflicts;
mod controls;
mod diagnostics;
mod directories;
mod duplicates;
mod duplication;
mod errors;
mod exclusions;
mod fast_move;
mod fast_verify;
mod prepared;
mod properties;
mod publication;
mod rate;
mod reconnect;
mod resume;
mod simulation;
mod staging;
mod tree_move;
use fast_move::EntryOutcome;
mod protocol;
use protocol::{Command, TransferState};
mod history;
mod journal;
mod queue;
mod row_queue;
mod scheduling;
mod selection;
mod snapshot;
mod space;
mod undo;
mod validation;
use serde_json::{json, Value};
use std::os::unix::fs::{symlink, MetadataExt, OpenOptionsExt};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    thread,
};

#[derive(Clone, Serialize, Deserialize)]
/// Une ligne de fichier, lien ou dossier, identifiée par sa position stable dans un lot.
struct Entry {
    #[serde(default)]
    /// Résultat de la vérification facultative d’un renommage rapide.
    fast_move_check: Option<fast_verify::Report>,
    #[serde(default)]
    /// Pause propre à cette ligne, distincte de la pause globale et de celle du lot.
    paused: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    /// Ligne reprise seule : elle avance malgré la pause globale, jusqu’à la prochaine commande globale.
    resumed: bool,
    #[serde(default)]
    /// Retrait visuel : conserve l’entrée et son journal tant que ses indices sont utilisés.
    hidden: bool,
    #[serde(default)]
    /// Demande d’arrêt coopérative propre à cette entrée.
    cancel: bool,
    #[serde(default)]
    /// Couple périphérique/inode de la source observé pendant l’analyse.
    identity: (u64, u64),
    /// Chemin de la source ; un lien est traité comme un élément à copier, pas à suivre.
    source: PathBuf,
    /// Chemin cible effectif, éventuellement modifié par un choix de renommage.
    destination: PathBuf,
    /// Type de ligne : file, link ou directory.
    kind: String,
    /// Nombre d’octets du fichier ordinaire ; nul pour les liens et dossiers.
    size: u64,
    /// Octets écrits dans la copie temporaire, avant publication éventuelle.
    copied: u64,
    /// Octets relus pour MD5, source et destination cumulées.
    verified: u64,
    /// Empreinte de la source lorsque la vérification MD5 a été effectuée.
    md5_source: Option<String>,
    /// Empreinte de la copie comparée à celle de la source.
    md5_destination: Option<String>,
    #[serde(default)]
    /// L’entrée était active lors d’un arrêt brutal et peut être contrôlée pour reprise.
    interrupted: bool,
    #[serde(default)]
    /// Contrôle du préfixe avant de réouvrir le temporaire en écriture.
    resume_checking: bool,
    #[serde(default)]
    resume_checked: u64,
    #[serde(default)]
    /// Position réellement réutilisée lors de la dernière reprise.
    resumed_from: u64,
    #[serde(default)]
    /// Comparaison des propriétés de la source et du résultat, sans valeurs privées d’attributs.
    properties: Option<properties::Report>,
    /// État métier sérialisé et interprété aussi par l’interface.
    state: TransferState,
    /// Dernière explication d’échec ou d’annulation de la ligne.
    error: String,
    #[serde(default)]
    /// Étapes persistées nécessaires à la remise en état de cette entrée.
    undo: Option<undo::Record>,
}
#[derive(Clone, Serialize, Deserialize)]
/// Un lot soumis par une action de copie ou de déplacement, avec ses options figées.
struct Job {
    /// Index strictement temporaire ; les clones et les journaux ne le conservent pas.
    #[serde(skip)]
    directory_index: directories::Cache,
    /// Les ajouts manuels sont analysés mais exigent une validation explicite.
    #[serde(default)]
    start_required: bool,
    #[serde(default)]
    /// Date d’ajout UTC en secondes Unix ; zéro désigne un ancien journal sans date connue.
    created_at: u64,
    #[serde(default)]
    /// Règles immuables du lot, réutilisées aux reprises et réactivations.
    exclusions: exclusions::Rules,
    #[serde(default)]
    allow_duplication: bool,
    #[serde(default)]
    duplicate_targets: std::collections::BTreeMap<PathBuf, PathBuf>,
    #[serde(default)]
    /// Suspend ce lot indépendamment des autres lots.
    paused: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    /// Lot repris seul malgré la pause globale, y compris pour ses lignes encore à analyser.
    resumed: bool,
    #[serde(default)]
    /// Ordre réel du dernier lancement, pour restaurer les remplacements en sens inverse.
    execution_order: u64,
    #[serde(default)]
    /// Plafond propre à cette demande, en octets/s ; zéro signifie illimité.
    rate_limit: u64,
    #[serde(default)]
    /// Indices annulés à réactiver après la phase de restauration préparatoire.
    retry_entries: Option<Vec<usize>>,
    #[serde(default)]
    /// Une réactivation complète doit aussi compléter une analyse interrompue.
    retry_all: bool,
    #[serde(skip)]
    /// Disques calculés à l’analyse ; None sérialise les copies classiques, hors exception de renommage.
    disks: Option<std::collections::BTreeSet<String>>,
    #[serde(default)]
    /// Renommages locaux sans MD5 ; aucune copie de secours ne démarre sous cette réservation.
    fast_move: bool,
    #[serde(skip)]
    /// Racines et destination normalisées, calculées hors du verrou de l’ordonnanceur.
    paths: Option<Vec<PathBuf>>,
    #[serde(skip)]
    /// Identités de destination normalisées par montage, dans l’ordre stable des entrées.
    destination_keys: Option<Vec<PathBuf>>,
    #[serde(skip)]
    /// Demandes actives au moment de l’ajout, même si elles finissent pendant l’analyse.
    dedup_candidates: Vec<u64>,
    #[serde(default)]
    /// Montages attendus : empêche de copier dans un point de montage devenu vide.
    connections: Vec<reconnect::Anchor>,
    #[serde(default)]
    /// None restaure tout le lot ; Some limite la restauration aux indices donnés.
    undo_entries: Option<Vec<usize>>,
    #[serde(default)]
    /// Les anciens historiques non journalisés sont consultables mais non restaurables.
    journaled: bool,
    #[serde(default)]
    /// Demande de restauration traitée en priorité par l’ordonnanceur.
    undo_requested: bool,
    #[serde(default)]
    /// Conserve une opération interrompue même si l’historique normal est désactivé.
    recovery: bool,
    #[serde(default)]
    /// Autorisation de créer des points de reprise, capturée à l’ajout du lot.
    resume_enabled: bool,
    #[serde(default)]
    /// Distingue une interruption récupérable d’une annulation volontaire.
    resume_pending: bool,
    #[serde(default)]
    /// Vérification facultative des propriétaires, permissions, ACL et attributs.
    verify_properties: bool,
    #[serde(default)]
    verify_fast_move: bool,
    #[serde(default)]
    /// Contrôle facultatif de la place requise par la file avant écriture.
    verify_space: bool,
    #[serde(default)]
    /// Capacité inconnue : avertissement persistant, jamais un motif d’arrêt.
    space_warning: String,
    /// Option MD5 capturée à la création, indépendante des changements futurs du réglage.
    verify_md5: bool,
    /// copy conserve les sources ; move les retire après validation du résultat.
    mode: String,
    /// Identifiant monotone utilisé par le protocole, l’interface et les temporaires.
    id: u64,
    /// Racines initialement sélectionnées, utilisées aussi pour compléter une réactivation.
    sources: Vec<PathBuf>,
    #[serde(default)]
    /// Noms d’origine conservés pour afficher les URL distantes à la place du montage interne.
    source_urls: Vec<String>,
    #[serde(default)]
    /// Adresse distante sans mot de passe, utilisée pour présenter le chemin de montage.
    destination_url: Option<String>,
    /// Dossier de destination du lot, validé lors de sa soumission.
    destination: PathBuf,
    /// État global du lot ; les états des fichiers restent détaillés dans entries.
    state: TransferState,
    /// Liste stable issue de l’analyse, normalement parents avant descendants.
    entries: Vec<Entry>,
    /// Erreur globale, notamment lors de l’analyse, du journal ou de la restauration.
    error: String,
    /// Demande d’arrêt du lot, vérifiée avant toute attente de pause.
    cancel: bool,
    /// Choix de conflit appliqué aux suivants : ask, skip, replace ou rename.
    policy: String,
    #[serde(skip)]
    /// Choix ponctuels par ligne ; chacun ne répond jamais à un autre conflit et n’est pas
    /// réutilisé après redémarrage.
    resolutions: std::collections::BTreeMap<usize, String>,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
/// État sérialisable du moteur ; les réservations de travailleurs ne sont pas persistées.
struct State {
    /// Index dérivé, toujours revalidé après retrait ou réorganisation du vecteur.
    #[serde(skip)]
    job_positions: std::cell::RefCell<std::collections::HashMap<u64, usize>>,
    #[serde(skip)]
    completion_claimed: bool,
    #[serde(skip)]
    work_epoch: u64,
    #[serde(skip)]
    last_work_command: String,
    #[serde(skip)]
    preparing: u64,
    #[serde(skip)]
    finalizing: u64,
    /// Politique par défaut, capturée dans chaque nouveau lot.
    #[serde(default = "conflicts::ask")]
    conflict_policy: String,
    /// Règles par défaut des futurs lots ; inclure les cachés préserve le comportement initial.
    exclusions: exclusions::Rules,
    /// Autorise uniquement les copies sur place, jamais les déplacements sur eux-mêmes.
    allow_duplication: bool,
    #[serde(skip)]
    /// Réservations en mémoire des lots exécutés ; absent du journal après arrêt.
    active: std::collections::HashMap<u64, Option<std::collections::BTreeSet<String>>>,
    /// Historique et file de travail dans leur ordre d’arrivée.
    jobs: Vec<snapshot::TrackedJob>,
    /// Pause globale de la file, en plus des pauses locales.
    paused: bool,
    #[serde(skip)]
    /// Distingue une pause récente d’une pause que le collage en arrière-plan peut lever.
    pause_epoch: u64,
    #[serde(skip)]
    /// Lots manuels autorisés en mémoire mais encore bloqués jusqu’à leur sauvegarde durable.
    pending_starts: std::collections::HashSet<u64>,
    /// Valeur par défaut pour les futures opérations.
    verify_md5: bool,
    verify_properties: bool,
    #[serde(default)]
    verify_fast_move: bool,
    #[serde(default)]
    /// Contrôle facultatif de la place requise par la file avant écriture.
    verify_space: bool,
    /// Reprend automatiquement les nouveaux lots interrompus au prochain lancement.
    resume_interrupted: bool,
    /// Dernier identifiant attribué ; évite de recycler ceux de l’historique.
    next_id: u64,
    /// Nombre d’éléments ignorés car leur opération était déjà prévue.
    duplicates_ignored: u64,
    /// Plafond total des copies, modifiable à chaud ; zéro signifie illimité.
    rate_limit: u64,
    /// Priorités persistées, indépendantes de l’ordre chronologique du journal.
    queue_order: Vec<u64>,
    /// Préordre visuel personnalisé, sans réindexer les entrées du journal.
    row_order: Vec<row_queue::Key>,
    #[serde(skip)]
    row_layout: Option<Arc<row_queue::Layout>>,
    #[serde(skip)]
    row_revision: u64,
    /// Empreintes des destinations prévues, pour écarter sans parcours les noms libres.
    #[serde(skip)]
    planned: staging::Planned,
    /// Compteur monotone de lancement pour les restaurations après réordonnancement.
    next_execution_order: u64,
    /// Conserve les lots terminés et les informations permettant leur restauration.
    keep_history: bool,
}
/// Copie des réglages, pour les rendre si leur enregistrement échoue.
struct Settings {
    conflict_policy: String,
    exclusions: exclusions::Rules,
    rate_limit: u64,
    flags: [bool; 7],
}
/// Ressources partagées par l’interface, l’analyse et les deux travailleurs.
/// Ordre de sauvegarde : writer puis state ; ne jamais conserver state en appelant save.
struct Shared {
    /// Sérialise les commandes avec la prise de garde de fin de file, jamais les E/S des travailleurs.
    requests: Mutex<()>,
    /// Analyses sans écriture, annulables indépendamment de la file de transfert.
    simulations: Mutex<simulation::Registry>,
    /// Protège les mutations d’état ; les longues copies travaillent hors de ce verrou.
    state: Mutex<State>,
    /// Budgets volatils, toujours verrouillés après state et jamais persistés.
    limiter: Mutex<rate::Limiter>,
    /// Réveille les travailleurs après changement de pause, conflit, réservation ou annulation.
    wake: Condvar,
    /// Sérialise les remplacements du journal temporaire commun.
    writer: Mutex<journal::Writer>,
    /// Exclut les restaurations et nettoyages de sauvegardes concurrents.
    maintenance: Mutex<()>,
    /// Des lots masqués pendant une restauration attendent leur nettoyage.
    cleanup: std::sync::atomic::AtomicBool,
    /// Journal persistant ; None pour les moteurs de test sans sauvegarde.
    history_path: Option<PathBuf>,
    /// Signal d’arrêt définitif contrôlé par les travailleurs.
    stop: std::sync::atomic::AtomicBool,
    /// Poignées jointes à la fermeture pour attendre la fin des deux travailleurs.
    worker: Mutex<Vec<thread::JoinHandle<()>>>,
}
#[derive(Clone)]
/// Poignée clonable du même moteur ; cloner cette valeur ne démarre pas de travailleur.
pub struct Engine {
    /// Même état et mêmes verrous pour toutes les poignées et tâches du moteur.
    shared: Arc<Shared>,
}

/// Type d’une ligne dont la source n’a pas pu être analysée : elle porte l’erreur et n’est jamais copiée.
const UNSCANNED: &str = "unscanned";
const NAME_NOT_UTF8: &str = "File name is not UTF-8: this version does not support it";
impl Entry {
    /// Une ligne sans historique, telle que la découvre une analyse.
    fn new(source: &Path, destination: &Path, kind: &str) -> Self {
        Self {
            paused: false,
            resumed: false,
            hidden: false,
            cancel: false,
            identity: (0, 0),
            source: source.into(),
            destination: destination.into(),
            kind: kind.into(),
            size: 0,
            copied: 0,
            verified: 0,
            properties: None,
            fast_move_check: None,
            md5_source: None,
            md5_destination: None,
            interrupted: false,
            resume_checking: false,
            resume_checked: 0,
            resumed_from: 0,
            state: TransferState::Waiting,
            error: String::new(),
            undo: None,
        }
    }
    /// Reste-t-il quelque chose à faire pour cette ligne ?
    fn pending(&self) -> bool {
        !terminal(&self.state)
            && self.state != TransferState::Skipped
            && !self.cancel
            && !self.hidden
    }
    fn unscanned(source: &Path, destination: &Path, error: String) -> Self {
        Self {
            state: TransferState::Error,
            error,
            ..Self::new(source, destination, UNSCANNED)
        }
    }
}

/// Un fichier suspendu rend son travailleur et son disque ; ce refus interne n’est jamais affiché.
const YIELDED: &str = "Row suspended for a resumed one";

impl State {
    /// Une commande globale remplace toutes les reprises de lignes isolées.
    fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        for job in &mut self.jobs {
            if job.resumed || job.entries.iter().any(|entry| entry.resumed) {
                job.resumed = false;
                for entry in &mut job.entries {
                    entry.resumed = false;
                }
            }
        }
    }
    /// Réglages des nouvelles demandes, et plafond global, tels qu’affichés dans les options.
    fn settings(&self) -> Settings {
        Settings {
            conflict_policy: self.conflict_policy.clone(),
            exclusions: self.exclusions.clone(),
            rate_limit: self.rate_limit,
            flags: [
                self.allow_duplication,
                self.verify_space,
                self.verify_fast_move,
                self.verify_properties,
                self.verify_md5,
                self.resume_interrupted,
                self.keep_history,
            ],
        }
    }
    fn restore_settings(&mut self, previous: Settings) {
        self.conflict_policy = previous.conflict_policy;
        self.exclusions = previous.exclusions;
        self.rate_limit = previous.rate_limit;
        [
            self.allow_duplication,
            self.verify_space,
            self.verify_fast_move,
            self.verify_properties,
            self.verify_md5,
            self.resume_interrupted,
            self.keep_history,
        ] = previous.flags;
    }
    /// Une ligne reprise seule échappe à la pause globale, jamais à celle de son lot ni à la sienne.
    fn row_ready(&self, job: &Job, entry: &Entry) -> bool {
        !job.paused && !entry.paused && (!self.paused || job.resumed || entry.resumed)
    }
    /// Vrai si le lot peut avancer, même pour une seule de ses lignes.
    fn job_ready(&self, job: &Job) -> bool {
        !job.paused
            && (!self.paused
                || job.resumed
                || job.entries.iter().any(|entry| {
                    entry.resumed
                        && !entry.paused
                        && !entry.cancel
                        && (entry.state == TransferState::Waiting
                            || (entry.kind != "directory"
                                && entry.state != TransferState::Skipped
                                && !terminal(&entry.state)))
                }))
    }
    /// Une ligne reprise seule attend-elle encore un travailleur ?
    fn resumed_work(&self) -> bool {
        self.paused
            && self.jobs.iter().any(|job| {
                !job.cancel
                    && !job.undo_requested
                    && !job.start_required
                    && !terminal(&job.state)
                    && job.entries.iter().any(|entry| {
                        entry.state == TransferState::Waiting
                            && !entry.cancel
                            && !entry.hidden
                            && self.row_ready(job, entry)
                    })
            })
    }
    /// Un travail suspendu libère son travailleur pour une ligne reprise seule ou une restauration.
    /// Sans cela, restaurer une ligne d’un lot attendrait sans fin sa voisine en pause.
    fn yield_wanted(&self) -> bool {
        self.jobs.iter().any(|job| job.undo_requested) || self.resumed_work()
    }
    /// Les chemins chauds évitent de rescanner l’historique pour chaque bloc d’octets.
    fn job_position(&self, id: u64) -> Option<usize> {
        let cached = self.job_positions.borrow().get(&id).copied();
        if let Some(index) = cached {
            if self.jobs.get(index).is_some_and(|job| job.id == id) {
                return Some(index);
            }
        }
        let position = self.jobs.iter().position(|job| job.id == id);
        let mut cache = self.job_positions.borrow_mut();
        if cache.len() > self.jobs.len().saturating_mul(2).max(64) {
            cache.clear();
        }
        if let Some(index) = position {
            cache.insert(id, index);
        } else {
            cache.remove(&id);
        }
        position
    }
}

impl Engine {
    #[cfg(test)]
    /// Crée un moteur de test sans journal sur disque.
    pub fn new() -> Self {
        let engine = Self::unstarted(State::default(), None);
        engine.start_workers();
        engine
    }
    /// Construit l’état sans travailleur ; le démarrage persistant doit d’abord valider son journal.
    fn unstarted(mut state: State, history_path: Option<PathBuf>) -> Self {
        if conflicts::parse(&json!(state.conflict_policy)).is_err() {
            state.conflict_policy = conflicts::ask();
        }
        state.next_execution_order = state.next_execution_order.max(state.next_id).max(
            state
                .jobs
                .iter()
                .map(|j| j.execution_order.max(j.id))
                .max()
                .unwrap_or(0),
        );
        Self {
            shared: Arc::new(Shared {
                requests: Mutex::new(()),
                simulations: Mutex::new(simulation::Registry::default()),
                state: Mutex::new(state),
                limiter: Mutex::new(rate::Limiter::default()),
                wake: Condvar::new(),
                writer: Mutex::new(journal::Writer::default()),
                maintenance: Mutex::new(()),
                cleanup: std::sync::atomic::AtomicBool::new(false),
                history_path,
                stop: std::sync::atomic::AtomicBool::new(false),
                worker: Mutex::new(Vec::new()),
            }),
        }
    }
    /// Les travailleurs ne deviennent propriétaires de l’état qu’après son initialisation.
    fn start_workers(&self) {
        // Deux travailleurs suffisent ; leur simple existence n’autorise pas deux copies sur un même disque.
        for _ in 0..2 {
            let worker = self.clone();
            let handle = thread::spawn(move || worker.work());
            self.shared.worker.lock().unwrap().push(handle);
        }
    }
    /// Valide et distribue une commande JSON. Les mutations d’état sont protégées
    /// par le mutex ; les sauvegardes et attentes se font après libération de ce verrou.
    pub fn request(&self, request: &str) -> Result<Value, String> {
        let v: Value = serde_json::from_str(request).map_err(|e| e.to_string())?;
        // Les analyses parcourent le disque hors du verrou des commandes : pause,
        // annulation et rafraîchissement restent disponibles pendant la simulation.
        if let Some(result) = self.simulation_request(&v) {
            return result;
        }
        let _request_guard = self.shared.requests.lock().unwrap();
        if self.shared.stop.load(std::sync::atomic::Ordering::SeqCst)
            && v["command"] != Command::Status.as_str()
            && v["command"] != Command::Shutdown.as_str()
        {
            return Err("Engine stopped".into());
        }
        let command =
            Command::from_wire(v["command"].as_str().unwrap_or("")).ok_or("Unknown command")?;
        {
            let mut state = self.shared.state.lock().unwrap();
            if state.completion_claimed
                && !matches!(
                    command,
                    Command::Status
                        | Command::Poll
                        | Command::ErrorReport
                        | Command::CompletionRelease
                        | Command::CompletionClear
                        | Command::Shutdown
                )
            {
                return Err(
                    "A completion action is being dispatched; no operation was added".into(),
                );
            }
            if !matches!(
                command,
                Command::Status
                    | Command::Poll
                    | Command::ErrorReport
                    | Command::Configure
                    | Command::SetRateLimit
                    | Command::CompletionClaim
                    | Command::CompletionRelease
                    | Command::Shutdown
            ) {
                state.work_epoch = state.work_epoch.saturating_add(1);
                state.last_work_command = command.as_str().into();
            }
        }
        let _mutation = snapshot::Mutation(!matches!(
            command,
            Command::Status | Command::Poll | Command::ErrorReport
        ));
        match command {
            Command::CompletionClaim => self.claim_completion(&v),
            Command::CompletionClear => {
                // Seule une fin de lot validée peut nettoyer tout en gardant les mutations bloquées.
                let state = self.shared.state.lock().unwrap();
                if !state.completion_claimed || !completion::idle(&state) {
                    return Err("The queue changed before the completion action".into());
                }
                drop(state);
                self.discard_history()?;
                Ok(json!({"ok": true}))
            }
            Command::CompletionRelease => {
                self.shared.state.lock().unwrap().completion_claimed = false;
                Ok(json!({"ok":true}))
            }
            Command::Poll => {
                if v["entry_deltas"].as_bool().unwrap_or(false) {
                    self.poll_changes(
                        v["since"].as_u64(),
                        true,
                        v["entry_updates"].as_bool().unwrap_or(false),
                    )
                } else {
                    self.poll(v["since"].as_u64())
                }
            }
            Command::ErrorReport => self.error_report(),
            Command::RetryErrors => self.retry_errors(&v),
            // Expose un instantané complet et la version du protocole aux clients Qt/CLI.
            Command::Status => {
                // La négociation client n’a besoin d’aucun fichier ni état d’historique.
                // Les clients/serveurs historiques peuvent toujours demander l’instantané complet.
                if v["summary"].as_bool() == Some(true) {
                    return Ok(json!({"protocol_version":protocol::VERSION}));
                }
                let mut state = self.shared.state.lock().unwrap();
                let view = row_queue::layout(&mut state);
                let mut value = serde_json::to_value(&*state).map_err(|e| e.to_string())?;
                value["protocol_version"] = json!(protocol::VERSION);
                value["parallel_limit"] = json!(2);
                value["queue_guard"] = completion::snapshot(&state);
                value["diagnostics"] =
                    diagnostics::snapshot(&mut state, &self.shared.limiter.lock().unwrap());
                value["queue_order"] = json!(queue::ids(&state));
                value["row_order"] = json!(view.ordered);
                Ok(value)
            }
            // Applique les valeurs par défaut ; les options déjà capturées par les lots restent valides.
            Command::SetRateLimit => self.set_rate_limit(&v),
            Command::Configure => {
                if v.get("verify_fast_move")
                    .is_some_and(|value| !value.is_boolean())
                {
                    return Err("Invalid fast-move verification option".into());
                }
                let policy = v.get("conflict_policy").map(conflicts::parse).transpose()?;
                let limit = v.get("rate_limit").map(rate::value).transpose()?;
                let exclusions = v
                    .get("exclusions")
                    .map(exclusions::Rules::parse)
                    .transpose()?;
                if policy.is_none()
                    && limit.is_none()
                    && exclusions.is_none()
                    && v["verify_fast_move"].as_bool().is_none()
                    && v["verify_md5"].as_bool().is_none()
                    && v["keep_history"].as_bool().is_none()
                    && v["resume_interrupted"].as_bool().is_none()
                    && v["verify_properties"].as_bool().is_none()
                    && v["verify_space"].as_bool().is_none()
                    && v["allow_duplication"].as_bool().is_none()
                {
                    return Err("Missing option".into());
                }
                let previous = {
                    let mut state = self.shared.state.lock().unwrap();
                    let previous = state.settings();
                    if let Some(policy) = policy {
                        state.conflict_policy = policy;
                    }
                    if let Some(rules) = exclusions {
                        state.exclusions = rules;
                    }
                    if let Some(limit) = limit {
                        if state.rate_limit != limit {
                            self.shared.limiter.lock().unwrap().reset_global();
                            state.rate_limit = limit;
                        }
                    }
                    if let Some(value) = v["allow_duplication"].as_bool() {
                        state.allow_duplication = value;
                    }
                    if let Some(value) = v["verify_space"].as_bool() {
                        state.verify_space = value;
                    }
                    if let Some(value) = v["verify_fast_move"].as_bool() {
                        state.verify_fast_move = value;
                    }
                    if let Some(value) = v["verify_properties"].as_bool() {
                        state.verify_properties = value;
                    }
                    if let Some(value) = v["verify_md5"].as_bool() {
                        state.verify_md5 = value;
                    }
                    if let Some(value) = v["resume_interrupted"].as_bool() {
                        state.resume_interrupted = value;
                    }
                    if let Some(value) = v["keep_history"].as_bool() {
                        state.keep_history = value;
                    }
                    previous
                };
                self.shared.wake.notify_all();
                if let Err(error) = self.save() {
                    // L’interface revient à l’ancien choix : le moteur ne doit pas appliquer l’autre.
                    // Au démarrage, elle affiche au contraire les choix mémorisés qu’elle transmet ici.
                    if v["startup"] != true {
                        self.shared.limiter.lock().unwrap().reset_global();
                        self.shared.state.lock().unwrap().restore_settings(previous);
                        self.shared.wake.notify_all();
                    }
                    return Err(error);
                }
                Ok(json!({"ok":true}))
            }
            // Valide le protocole puis réserve le lot avant ses contrôles de chemins en arrière-plan.
            Command::StartPrepared => self.start_prepared(&v),
            Command::Enqueue => {
                if v.get("prepare_only")
                    .is_some_and(|value| !value.is_boolean())
                {
                    return Err("Invalid preparation option".into());
                }
                if v.get("verify_fast_move")
                    .is_some_and(|value| !value.is_boolean())
                {
                    return Err("Invalid fast-move verification option".into());
                }
                let request_policy = v.get("conflict_policy").map(conflicts::parse).transpose()?;
                let request_rate = v
                    .get("rate_limit")
                    .map(rate::value)
                    .transpose()?
                    .unwrap_or(0);
                let exclusions = v
                    .get("exclusions")
                    .map(exclusions::Rules::parse)
                    .transpose()?;
                let mode = v["mode"].as_str().unwrap_or("copy").to_owned();
                if !["copy", "move"].contains(&mode.as_str()) {
                    return Err("Invalid transfer type".into());
                }
                let destination = v["destination"]
                    .as_str()
                    .filter(|path| !path.is_empty())
                    .ok_or("Missing or empty destination")?;
                let sources: Vec<PathBuf> = v["sources"]
                    .as_array()
                    .ok_or("Missing sources")?
                    .iter()
                    .map(|s| {
                        s.as_str()
                            .filter(|path| !path.is_empty())
                            .map(PathBuf::from)
                            .ok_or("Invalid or empty source")
                    })
                    .collect::<Result<_, _>>()?;
                if sources.is_empty() {
                    return Err("No files to copy".into());
                }
                let destination = std::path::absolute(destination).map_err(|e| e.to_string())?;
                let sources = sources
                    .into_iter()
                    .map(|p| {
                        if p.is_absolute() {
                            Ok(p)
                        } else {
                            std::env::current_dir().map(|d| d.join(p))
                        }
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| e.to_string())?;
                let source_urls = match v.get("source_urls") {
                    None => Vec::new(),
                    Some(value) => {
                        let values = value.as_array().ok_or("Invalid source origins")?;
                        if values.len() != sources.len() {
                            return Err("Inconsistent source origins".into());
                        }
                        values
                            .iter()
                            .map(|value| {
                                value
                                    .as_str()
                                    .map(str::to_owned)
                                    .ok_or_else(|| "Invalid source origin".to_owned())
                            })
                            .collect::<Result<Vec<_>, _>>()?
                    }
                };
                let destination_url = match v.get("destination_url") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(
                        value
                            .as_str()
                            .filter(|value| !value.is_empty())
                            .ok_or("Invalid destination origin")?
                            .to_owned(),
                    ),
                };
                let (id, pause_epoch) = {
                    let mut state = self.shared.state.lock().unwrap();
                    let dedup_candidates = state
                        .jobs
                        .iter()
                        .filter(|j| !terminal(&j.state) && !j.cancel && !j.undo_requested)
                        .map(|j| j.id)
                        .collect::<Vec<_>>();
                    state.next_id += 1;
                    let id = state.next_id;
                    let verify_md5 = v["verify_md5"].as_bool().unwrap_or(state.verify_md5);
                    let verify_fast_move = v["verify_fast_move"]
                        .as_bool()
                        .unwrap_or(state.verify_fast_move);
                    let verify_properties = v["verify_properties"]
                        .as_bool()
                        .unwrap_or(state.verify_properties);
                    let verify_space = v["verify_space"].as_bool().unwrap_or(state.verify_space);
                    let resume_enabled = state.resume_interrupted && destination_url.is_none();
                    let exclusions = exclusions.unwrap_or_else(|| state.exclusions.clone());
                    let policy = request_policy.unwrap_or_else(|| state.conflict_policy.clone());
                    let allow_duplication = v["allow_duplication"]
                        .as_bool()
                        .unwrap_or(state.allow_duplication);
                    // Une demande manuelle ne retient la file que lorsqu’aucun
                    // travail déjà autorisé n’attend, ne s’analyse ou ne s’exécute.
                    let start_required = v["prepare_only"].as_bool().unwrap_or(false)
                        && !state
                            .jobs
                            .iter()
                            .any(|j| !j.start_required && !terminal(&j.state) && !j.cancel);
                    state.jobs.push(
                        Job {
                            directory_index: Default::default(),
                            start_required,
                            created_at: std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs(),
                            exclusions,
                            allow_duplication,
                            duplicate_targets: Default::default(),
                            paused: false,
                            resumed: false,
                            execution_order: 0,
                            rate_limit: request_rate,
                            retry_entries: None,
                            retry_all: false,
                            disks: None,
                            fast_move: false,
                            paths: None,
                            destination_keys: None,
                            dedup_candidates,
                            connections: Vec::new(),
                            undo_entries: None,
                            journaled: true,
                            undo_requested: false,
                            recovery: false,
                            resume_enabled,
                            resume_pending: false,
                            verify_md5,
                            verify_properties,
                            verify_fast_move,
                            verify_space,
                            space_warning: String::new(),
                            mode,
                            id,
                            sources: sources.clone(),
                            source_urls,
                            destination_url,
                            destination: destination.clone(),
                            state: TransferState::Scanning,
                            entries: vec![],
                            error: String::new(),
                            cancel: false,
                            policy,
                            resolutions: Default::default(),
                        }
                        .into(),
                    );
                    (id, state.pause_epoch)
                };
                if let Err(error) = self.save() {
                    // Aucun analyseur n’a encore été lancé : terminer le lot pour éviter une attente sans fin.
                    self.update(id, |job| {
                        job.cancel = true;
                        job.resume_pending = false;
                        job.state = TransferState::Error;
                        job.error = error.clone();
                    });
                    return Err(error);
                }
                let engine = self.clone();
                self.spawn_preparation(
                    id,
                    v["background"].as_bool() == Some(true)
                        && !v["prepare_only"].as_bool().unwrap_or(false),
                    pause_epoch,
                    move || {
                        let destination = engine.validate_roots(id, &sources, &destination)?;
                        let mut entries = Vec::new();
                        for source in &sources {
                            engine.scan(
                                id,
                                source,
                                &destination.join(source.file_name().ok_or("Invalid source")?),
                                &mut entries,
                            )?;
                        }
                        let disks = scheduling::disks_for_entries(&entries);
                        Ok((destination, entries, disks))
                    },
                );
                Ok(json!({"id": id}))
            }
            // La pause ne termine aucun travailleur : le réveil leur fait relire les indicateurs.
            Command::Pause => {
                let paused = controls::pause_value(&v)?;
                let selected = {
                    let mut state = self.shared.state.lock().unwrap();
                    state.set_paused(paused);
                    state.pause_epoch = state.pause_epoch.wrapping_add(1);
                    let mut selected = std::collections::BTreeSet::new();
                    if !state.paused {
                        for job in &mut state.jobs {
                            if job.start_required {
                                selected.insert(job.id);
                                job.start_required = false;
                            }
                        }
                    }
                    state.pending_starts.extend(selected.iter().copied());
                    selected
                };
                self.commit_prepared_start(&selected)?;
                Ok(json!({"ok":true}))
            }
            // Le protocole historique reste disponible ; une restauration demande d’abord l’arrêt du lot.
            Command::Cancel | Command::CancelMany | Command::UndoMany => {
                let undo = v["command"] == Command::UndoMany.as_str();
                let ids: Vec<u64> = if let Some(id) = v["id"].as_u64() {
                    vec![id]
                } else {
                    v["ids"]
                        .as_array()
                        .ok_or("No operation selected")?
                        .iter()
                        .map(|id| id.as_u64().ok_or("Invalid identifier"))
                        .collect::<Result<_, _>>()?
                };
                if ids.is_empty() {
                    return Err("No operation selected".into());
                }
                {
                    let mut state = self.shared.state.lock().unwrap();
                    if ids.iter().any(|id| !state.jobs.iter().any(|j| j.id == *id)) {
                        return Err("Operation not found".into());
                    }
                    if undo
                        && state
                            .jobs
                            .iter()
                            .any(|j| ids.contains(&j.id) && !j.journaled)
                    {
                        return Err("This operation comes from an older version without a journal. Its history is available, but automatic restoration is unavailable".into());
                    }
                    for job in &mut state.jobs {
                        if ids.contains(&job.id) {
                            job.cancel = true;
                            job.resume_pending = false;
                            if undo && job.state != TransferState::Undone {
                                job.retry_entries = None;
                                job.retry_all = false;
                                job.undo_entries = None;
                                job.undo_requested = true;
                                if terminal(&job.state) || job.state == TransferState::Scanning {
                                    job.state = TransferState::UndoWaiting;
                                }
                            } else if job.state == TransferState::Scanning {
                                job.state = TransferState::Cancelled;
                            }
                        }
                    }
                }
                self.save()?;
                self.shared.wake.notify_all();
                Ok(json!({"ok":true}))
            }
            // La réponse remet la ligne en attente ; all répond aussi aux autres conflits, présents et futurs.
            Command::Resolve => {
                let id = v["id"].as_u64().ok_or("Missing identifier")?;
                let action = v["action"].as_str().ok_or("Missing choice")?;
                if !["skip", "replace", "rename"].contains(&action) {
                    return Err("Invalid choice".into());
                }
                {
                    let mut state = self.shared.state.lock().unwrap();
                    let job = state
                        .jobs
                        .iter_mut()
                        .find(|job| job.id == id)
                        .ok_or("Operation not found")?;
                    // L’interface transmet l’indice affiché : un choix périmé ne doit pas
                    // répondre au conflit suivant du même lot. Les anciens clients peuvent l’omettre.
                    let waiting =
                        |entry: &Entry| entry.state == TransferState::Conflict && !entry.cancel;
                    let pending = if let Some(value) = v.get("index") {
                        let index = value
                            .as_u64()
                            .and_then(|i| usize::try_from(i).ok())
                            .ok_or("Invalid conflict index")?;
                        job.entries.get(index).is_some_and(waiting).then_some(index)
                    } else {
                        job.entries.iter().position(waiting)
                    };
                    let Some(index) = pending.filter(|_| !job.cancel) else {
                        return Err(
                            "This conflict is no longer pending. The list will be refreshed".into(),
                        );
                    };
                    job.resolutions.insert(index, action.into());
                    let all = v["all"].as_bool() == Some(true);
                    if all {
                        job.policy = action.into();
                    }
                    for (row, entry) in job.entries.iter_mut().enumerate() {
                        if (all || row == index) && waiting(entry) {
                            entry.state = TransferState::Waiting;
                        }
                    }
                    if job.state == TransferState::Conflict {
                        job.state = TransferState::Waiting;
                    }
                    // Un travailleur encore occupé par ce lot revient à cette ligne après son fichier courant.
                    state.row_revision = snapshot::touch();
                }
                self.shared.wake.notify_all();
                Ok(json!({"ok":true}))
            }
            Command::ResumeInterrupted => {
                let ids = v["ids"]
                    .as_array()
                    .ok_or("Missing identifiers")?
                    .iter()
                    .map(|id| id.as_u64().ok_or("Invalid identifier"))
                    .collect::<Result<Vec<_>, _>>()?;
                self.resume_interrupted(&ids)
            }
            Command::ReorderRows => self.reorder_rows(&v),
            Command::ReorderQueue => self.reorder_queue(&v),
            Command::CancelAll => self.cancel_all(),
            Command::UndoAll => self.undo_all(),
            Command::PauseSelection | Command::RetrySelection => self.control_selection(&v),
            Command::DeleteSelection
            | Command::BackspaceSelection
            | Command::UndoSelection
            | Command::CancelSelection => self.delete_selection(&v),
            // Efface l’historique terminé et ses sauvegardes, pas les copies publiées.
            Command::Clear => {
                self.discard_or_defer(None)?;
                Ok(json!({"ok":true}))
            }
            // Refuse toute fermeture avec opération active, puis attend les travailleurs après réveil.
            Command::Shutdown => {
                if self.shared.state.lock().unwrap().jobs.iter().any(|j| {
                    (!terminal(&j.state)
                        && (!j.start_required || j.state == TransferState::Scanning))
                        || j.undo_requested
                }) {
                    return Err("Operations are still active".into());
                }
                {
                    // Done peut précéder le dernier fsync et la libération de la réservation.
                    // Attendre avant le nettoyage évite de conserver un historique pourtant désactivé.
                    let mut state = self.shared.state.lock().unwrap();
                    while !state.active.is_empty() || state.preparing != 0 || state.finalizing != 0
                    {
                        state = self.shared.wake.wait(state).unwrap();
                    }
                }
                let finished = {
                    let state = self.shared.state.lock().unwrap();
                    (!state.keep_history).then(|| {
                        // Une opération interrompue reste récupérable même sans historique,
                        // comme au chargement du journal.
                        state
                            .jobs
                            .iter()
                            .filter(|job| !job.recovery)
                            .map(|job| job.id)
                            .collect::<std::collections::HashSet<_>>()
                    })
                };
                if let Some(finished) = finished {
                    self.discard_jobs(Some(&finished))?;
                }
                self.save()?;
                {
                    // Le même verrou protège le prédicat d’attente : aucun travailleur ne peut s’endormir après le réveil.
                    let _state = self.shared.state.lock().unwrap();
                    self.shared
                        .stop
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    self.shared.wake.notify_all();
                }
                // Les simulations n’écrivent rien et ne retardent pas la fermeture.
                for (_, flag) in std::mem::take(&mut self.shared.simulations.lock().unwrap().tasks)
                {
                    flag.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                for handle in self.shared.worker.lock().unwrap().drain(..) {
                    let _ = handle.join();
                }
                self.checkpoint_history()?;
                Ok(json!({"ok":true}))
            }
            _ => Err("Unknown command".into()),
        }
    }
    /// Modifie un lot s’il existe encore et réveille les travailleurs en attente.
    /// Cette méthode ne persiste pas à elle seule les changements.
    fn update(&self, id: u64, update: impl FnOnce(&mut snapshot::TrackedJob)) {
        let mut state = self.shared.state.lock().unwrap();
        if let Some(index) = state.job_position(id) {
            update(&mut state.jobs[index]);
        }
        self.shared.wake.notify_all();
    }
    /// Modifie une seule ligne : ni le journal ni l’interface ne relisent le reste du lot.
    /// Aucun réveil : la fin de branche débloque les lots suivants, et réveiller le travailleur
    /// inactif à chaque étape lui faisait recalculer toute la file sous le verrou.
    fn update_entry(&self, id: u64, index: usize, update: impl FnOnce(&mut Entry)) {
        let mut state = self.shared.state.lock().unwrap();
        if let Some(position) = state.job_position(id) {
            if let Some(entry) = state.jobs[position].entry_mut(index) {
                update(entry);
            }
        }
    }
    /// Reporte l’état des lignes sur leurs dossiers, sans marquer le lot entier comme modifié.
    fn finish_directories(&self, id: u64) {
        let mut state = self.shared.state.lock().unwrap();
        if let Some(position) = state.job_position(id) {
            state.jobs[position].finish_directories();
        }
    }
    /// Publie les compteurs sans réveiller les attentes de pause ou l’ordonnanceur.
    fn progress(&self, id: u64, index: usize, counter: snapshot::Counter, value: u64) {
        let mut state = self.shared.state.lock().unwrap();
        if let Some(position) = state.job_position(id) {
            state.jobs[position].set_counter(index, counter, value);
        }
    }
    /// Ne pas attribuer comme suffixe un nom déjà prévu par un autre fichier de la file.
    fn available_queued_name(&self, id: u64, index: usize, path: &Path) -> Result<PathBuf, String> {
        let normalized_parent = {
            let state = self.shared.state.lock().unwrap();
            state
                .jobs
                .iter()
                .find(|j| j.id == id)
                .and_then(|j| j.destination_keys.as_ref())
                .and_then(|keys| keys.get(index))
                .and_then(|key| key.parent())
                .map(Path::to_path_buf)
        };
        available_name(path, |candidate| {
            let mut state = self.shared.state.lock().unwrap();
            staging::queued(&mut state, (id, index), candidate)
                || normalized_parent.as_ref().is_some_and(|parent| {
                    candidate.file_name().is_some_and(|name| {
                        staging::queued(&mut state, (id, index), &parent.join(name))
                    })
                })
        })
    }
    /// Un nom issu d’un conflit peut changer les dépendances et le parent visuel indexés.
    fn set_destination(&self, id: u64, index: usize, destination: &Path) {
        let changed = {
            let state = self.shared.state.lock().unwrap();
            state
                .jobs
                .iter()
                .find(|j| j.id == id)
                .is_some_and(|j| j.entries[index].destination != destination)
        };
        if !changed {
            return;
        }
        // Les montages sont consultés hors verrou ; seul le travailleur de copie change ce nom.
        let key = fast_move::destination_keys(std::iter::once(destination.to_path_buf()))
            .and_then(|mut keys| keys.pop());
        let mut state = self.shared.state.lock().unwrap();
        if let Some(job) = state.jobs.iter_mut().find(|j| j.id == id) {
            // Marquer une seule ligne : réécrire tout le lot à chaque conflit serait quadratique.
            if let Some(entry) = job.entry_mut(index) {
                entry.destination = destination.to_path_buf();
            }
            let names = [Some(destination.to_path_buf()), key.clone()];
            job.set_destination_key(index, key);
            state.planned.add(id, names.into_iter().flatten());
            state.row_layout = None;
        }
    }
    /// Énumère une source en profondeur, parents avant enfants, sans suivre les liens.
    /// Enregistre l’identité initiale des éléments ; un élément illisible ou d’un type spécial
    /// devient une ligne en erreur, sans empêcher le transfert de ses voisins.
    fn scan(
        &self,
        id: u64,
        source: &Path,
        destination: &Path,
        entries: &mut Vec<Entry>,
    ) -> Result<(), String> {
        let rules = self
            .shared
            .state
            .lock()
            .unwrap()
            .jobs
            .iter()
            .find(|job| job.id == id)
            .ok_or("Operation absent")?
            .exclusions
            .clone();
        let destination = self.duplicate_target(id, source, destination)?;
        self.scan_selected(id, source, &destination, entries, &rules)
    }
    /// Les descendants exclus ne sont jamais énumérés ; les liens restent des entrées de fichier.
    fn scan_selected(
        &self,
        id: u64,
        source: &Path,
        destination: &Path,
        entries: &mut Vec<Entry>,
        rules: &exclusions::Rules,
    ) -> Result<(), String> {
        // Préordre explicite : la profondeur des dossiers ne consomme pas la pile du travailleur.
        enum Task {
            Entry(PathBuf, PathBuf),
            Children(std::vec::IntoIter<fs::DirEntry>, PathBuf),
        }
        let mut pending = vec![Task::Entry(source.into(), destination.into())];
        while let Some(task) = pending.pop() {
            let root = matches!(task, Task::Entry(..));
            let (source, destination) = match task {
                Task::Entry(source, destination) => (source, destination),
                Task::Children(mut children, destination) => {
                    let Some(child) = children.next() else {
                        continue;
                    };
                    let paths = (child.path(), destination.join(child.file_name()));
                    pending.push(Task::Children(children, destination));
                    paths
                }
            };
            let (source, destination) = (source.as_path(), destination.as_path());
            {
                let state = self.shared.state.lock().unwrap();
                if state
                    .job_position(id)
                    .is_none_or(|index| state.jobs[index].cancel)
                {
                    return Err("Canceled".into());
                }
            }
            if source.to_str().is_none() || destination.to_str().is_none() {
                // Le protocole et le journal sont en UTF-8 : afficher un nom approché, jamais utilisé pour copier.
                let shown = |path: &Path| PathBuf::from(path.to_string_lossy().into_owned());
                entries.push(Entry::unscanned(
                    &shown(source),
                    &shown(destination),
                    NAME_NOT_UTF8.into(),
                ));
                continue;
            }
            let name = source
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or("Invalid copy source.")?;
            if !rules.include_hidden && name.starts_with('.') {
                continue;
            }
            reconnect::clear_io();
            let meta = match fs::symlink_metadata(source) {
                Ok(meta) => meta,
                Err(error) => {
                    let error = format!("{} : {}", source.display(), reconnect::io_error(error));
                    // Une racine absente ou un volume débranché concerne le lot entier.
                    if root {
                        return Err(error);
                    }
                    self.check_connection(id)?;
                    entries.push(Entry::unscanned(source, destination, error));
                    continue;
                }
            };
            if rules.excludes(name, meta.is_dir()) {
                continue;
            }
            let Some(kind) = source_kind(&meta) else {
                let error = format!("Unsupported special file: {}", source.display());
                entries.push(Entry::unscanned(source, destination, error));
                continue;
            };
            // Lire le dossier avant de l’ajouter : illisible, il ne doit pas créer une cible vide annoncée OK.
            let mut children = Vec::new();
            if kind == "directory" {
                match fs::read_dir(source).and_then(Iterator::collect::<Result<Vec<_>, _>>) {
                    Ok(found) => children = found,
                    Err(error) => {
                        let error = reconnect::io_error(error);
                        self.check_connection(id)?;
                        let error = format!("Source folder {}: {error}", source.display());
                        entries.push(Entry::unscanned(source, destination, error));
                        continue;
                    }
                }
            }
            entries.push(Entry {
                identity: (meta.dev(), meta.ino()),
                size: if kind == "file" { meta.len() } else { 0 },
                ..Entry::new(source, destination, kind)
            });
            if kind == "directory" {
                sort_children(&mut children);
                // Garder l’itérateur évite deux chemins complets supplémentaires par frère en attente.
                pending.push(Task::Children(children.into_iter(), destination.into()));
            }
        }
        Ok(())
    }
    /// Vérifie l’arrêt et la pause à l’échelle du lot.
    fn checkpoint(&self, id: u64) -> Result<(), String> {
        self.checkpoint_for(id, None, false)
    }
    /// Ajoute au contrôle du lot les demandes de pause et d’annulation d’une ligne.
    fn checkpoint_entry(&self, id: u64, index: usize) -> Result<(), String> {
        self.checkpoint_for(id, Some(index), false)
    }
    /// Contrôle des seules étapes où la ligne peut être rendue sans rien perdre.
    fn checkpoint_or_yield(&self, id: u64, index: usize) -> Result<(), String> {
        self.checkpoint_for(id, Some(index), true)
    }
    /// Attend sur la condition de réveil tant qu’une pause s’applique. L’annulation
    /// est vérifiée avant la pause pour pouvoir arrêter un transfert déjà suspendu.
    fn checkpoint_for(&self, id: u64, index: Option<usize>, yielding: bool) -> Result<(), String> {
        let mut state = self.shared.state.lock().unwrap();
        loop {
            if checkpoint_ready(&state, id, index)? {
                return Ok(());
            }
            if state.yield_wanted() {
                // Une étape courte déjà engagée se termine : l’abandonner au milieu serait moins sûr,
                // et attendre bloquerait la restauration ou la ligne reprise.
                return if yielding {
                    Err(YIELDED.into())
                } else {
                    Ok(())
                };
            }
            state = self
                .shared
                .wake
                .wait_timeout(state, std::time::Duration::from_millis(500))
                .unwrap()
                .0;
            let cancelled = state.jobs.iter().find(|j| j.id == id).is_none_or(|j| {
                j.cancel || index.is_some_and(|i| j.entries.get(i).is_none_or(|e| e.cancel))
            });
            if !cancelled && index.is_some() && reconnect::probe_due() {
                drop(state);
                self.check_connection(id)?;
                state = self.shared.state.lock().unwrap();
            }
        }
    }
    /// Réserve un travail, effectue ses entrées puis libère les disques réservés.
    /// Les erreurs et annulations sont distinguées pour préserver les autres lignes ;
    /// les restaurations passent par la même réservation exclusive.
    fn work(&self) {
        loop {
            // Sélection et réservation restent atomiques sous state pour éviter le double départ du même lot.
            let (job, rollback, plan, roots, row_revision) = {
                let mut state = self.shared.state.lock().unwrap();
                loop {
                    if self.shared.stop.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    if let Some((id, rollback)) = scheduling::next(&mut state) {
                        let (plan, roots, row_revision) = if rollback {
                            (Vec::new(), Default::default(), state.row_revision)
                        } else {
                            row_queue::branch(&mut state, id)
                        };
                        // Une simple finalisation de lignes annulées n’est pas une nouvelle écriture.
                        let starting = !rollback
                            && state.jobs.iter().find(|j| j.id == id).is_some_and(|j| {
                                plan.iter().any(|i| {
                                    let e = &j.entries[*i];
                                    e.state == TransferState::Waiting
                                        && !e.cancel
                                        && !e.hidden
                                        && !e.paused
                                })
                            });
                        if starting {
                            state.next_execution_order =
                                state.next_execution_order.saturating_add(1);
                        }
                        let sequence = state.next_execution_order;
                        let job = state.jobs.iter_mut().find(|j| j.id == id).unwrap();
                        if starting {
                            job.set_execution_order(sequence);
                        }
                        job.set_state(if rollback {
                            TransferState::Undoing
                        } else {
                            TransferState::Running
                        });
                        let job = job.snapshot();
                        state.active.insert(id, job.disks.clone());
                        break (job, rollback, plan, roots, row_revision);
                    }
                    state = self.shared.wake.wait(state).unwrap();
                }
            };
            if rollback {
                let id = job.id;
                self.rollback(job);
                let _finalization = completion::Activity::new(self.clone(), false);
                self.release_worker(id);
                self.finish_deferred_cleanup();
                continue;
            }
            // Un refus précède toute création de dossier ou fichier du lot.
            if job.verify_space {
                if let Err(error) = self.check_queue_space(job.id) {
                    self.refuse_space(job.id, error);
                    let _ = self.save();
                    self.release_worker(job.id);
                    continue;
                }
            }
            self.update(job.id, |j| j.set_state(TransferState::Running));
            let mut had_error = job.entries.iter().any(|e| e.state == TransferState::Error);
            let mut requeue = false;
            let mut folders = FolderPace::default();
            let mut completed_trees = Vec::<std::ops::Range<usize>>::new();
            let branch_clock = std::time::Instant::now();
            let first_root = plan.first().copied();
            for index in plan {
                let entry = &job.entries[index];
                // Entre deux branches, rendre la main comme si chacune avait été réservée seule.
                if Some(index) != first_root
                    && roots.contains(&index)
                    && (branch_clock.elapsed() >= row_queue::BRANCH_SLICE
                        || row_queue::must_yield(&self.shared.state.lock().unwrap(), job.id))
                {
                    requeue = true;
                    break;
                }
                if completed_trees.iter().any(|range| range.contains(&index)) {
                    continue;
                }
                if self.shared.state.lock().unwrap().row_revision != row_revision {
                    requeue = true;
                    break;
                }
                // Annulation ou mise de côté : la fin de boucle distingue ce qui reste en attente.
                if self.checkpoint_for(job.id, None, true).is_err() {
                    break;
                }
                let skipped = {
                    let mut state = self.shared.state.lock().unwrap();
                    let suspended = {
                        let current = state.jobs.iter().find(|j| j.id == job.id).unwrap();
                        !state.row_ready(current, &current.entries[index])
                    };
                    let current = state.jobs.iter_mut().find(|j| j.id == job.id).unwrap();
                    let e = &current.entries[index];
                    let ended = terminal(&e.state) || e.state == TransferState::Skipped;
                    let (skipped, next) = if suspended && !e.cancel {
                        (true, None)
                    } else if e.cancel || e.hidden || ended {
                        (true, (!ended).then_some(TransferState::Cancelled))
                    } else if e.state == TransferState::Conflict {
                        (true, None)
                    } else {
                        (false, Some(TransferState::Running))
                    };
                    if let Some(next) = next {
                        if let Some(entry) = current.entry_mut(index) {
                            entry.state = next;
                        }
                    }
                    skipped
                };
                if skipped {
                    folders.run(|| self.finish_directories(job.id));
                    continue;
                }

                let result =
                    self.copy_entry(job.id, index, entry, job.mode == "move", job.verify_md5);
                // Refus reçu avant toute écriture : la ligne redevient simplement en attente.
                let result = match result {
                    Err(error) if error == YIELDED => {
                        self.update_entry(job.id, index, |entry| {
                            entry.state = TransferState::Waiting;
                            entry.resume_checking = false;
                        });
                        Ok(EntryOutcome::Yielded)
                    }
                    result => result,
                };
                if let Ok(EntryOutcome::TreeComplete(end)) = &result {
                    completed_trees.push(index..*end);
                }
                if matches!(result, Ok(EntryOutcome::Requeue | EntryOutcome::Yielded)) {
                    requeue = true;
                    break;
                }
                if matches!(result, Ok(EntryOutcome::Undecided)) {
                    folders.run(|| self.finish_directories(job.id));
                    continue;
                }
                if let Err(error) = &result {
                    if self.park_disconnected(job.id, index, error) {
                        requeue = true;
                        break;
                    }
                }
                {
                    let mut state = self.shared.state.lock().unwrap();
                    if let Some(position) = state.job_position(job.id) {
                        state.jobs[position].forget_resolution(index);
                    }
                }
                if let Err(error) = result {
                    let cancelled = self
                        .shared
                        .state
                        .lock()
                        .unwrap()
                        .jobs
                        .iter()
                        .find(|j| j.id == job.id)
                        .is_none_or(|j| j.cancel || j.entries[index].cancel);
                    if !cancelled {
                        had_error = true;
                    }
                    self.update(job.id, |j| {
                        // Une erreur de synchronisation peut suivre le renommage physique du bloc.
                        // Ne jamais rejouer ses enfants ni écraser leurs journaux avec une nouvelle copie.
                        let end = if j.entries[index]
                            .undo
                            .as_ref()
                            .is_some_and(|record| record.directory_move)
                        {
                            index
                                + j.entries[index..]
                                    .iter()
                                    .take_while(|child| child.source.starts_with(&entry.source))
                                    .count()
                        } else {
                            index + 1
                        };
                        completed_trees.push(index..end);
                        for index in index..end {
                            if let Some(current) = j.entry_mut(index) {
                                current.state = if cancelled {
                                    TransferState::Cancelled
                                } else {
                                    TransferState::Error
                                };
                                current.error = error.clone();
                            }
                        }
                    });
                }
                folders.run(|| self.finish_directories(job.id));
            }
            self.finish_directories(job.id);
            // Une demande peut contenir plusieurs racines séparées par celles d’autres demandes.
            // Rendre la réservation à chaque branche permet de respecter cet ordre sans interrompre un fichier.
            if !requeue {
                // Décider et écrire sous le même verrou : une réponse reçue entre les deux serait effacée,
                // et le lot resterait en conflit sans que rien ne le relance.
                let mut state = self.shared.state.lock().unwrap();
                if let Some(left) = row_queue::remaining(&mut state, job.id) {
                    if let Some(position) = state.job_position(job.id) {
                        let current = &mut state.jobs[position];
                        if current.state != TransferState::DeviceWaiting {
                            current.set_state(left);
                        }
                    }
                    drop(state);
                    self.release_worker(job.id);
                    continue;
                }
            }
            // Un EXDEV inattendu libère d’abord l’exception de parallélisme ; le lot reprendra en copie classique.
            if requeue {
                self.update(job.id, |current| {
                    if current.state != TransferState::DeviceWaiting {
                        current.set_state(TransferState::Waiting);
                    }
                });
                self.release_worker(job.id);
                continue;
            }
            // Les dossiers source sont retirés à la fin, en ordre inverse, et seulement s’ils sont vides.
            // Chacun attend son propre contenu : une erreur ailleurs dans le lot ne le retient pas.
            if job.mode == "move" {
                for (index, entry) in job.entries.iter().enumerate().rev() {
                    if entry.kind != "directory" {
                        continue;
                    }
                    if self
                        .shared
                        .state
                        .lock()
                        .unwrap()
                        .jobs
                        .iter()
                        .find(|j| j.id == job.id)
                        .unwrap()
                        .entries[index]
                        .state
                        != TransferState::Done
                    {
                        continue;
                    }
                    if let Err(error) = self.check_connection(job.id) {
                        if self.park_disconnected(job.id, index, &error) {
                            requeue = true;
                            break;
                        }
                    }
                    let mut record = self
                        .shared
                        .state
                        .lock()
                        .unwrap()
                        .jobs
                        .iter()
                        .find(|j| j.id == job.id)
                        .unwrap()
                        .entries[index]
                        .undo
                        .clone()
                        .unwrap_or_default();
                    if record.source_dir_removed
                        && fs::symlink_metadata(&entry.source)
                            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                    {
                        continue;
                    }
                    if self.checkpoint(job.id).is_err() {
                        break;
                    }
                    match undo::Stamp::read(&entry.source) {
                        Ok(stamp) => {
                            record.source_stamp = Some(stamp.with_date(record.folder_date));
                        }
                        Err(error) => {
                            if self.park_disconnected(job.id, index, &error) {
                                requeue = true;
                                break;
                            }
                            had_error = true;
                            self.fail_entry(job.id, index, error);
                            continue;
                        }
                    }
                    record.source_dir_removed = true;
                    if let Err(error) = self.record(job.id, index, record.clone()) {
                        had_error = true;
                        self.fail_entry(job.id, index, error);
                        continue;
                    }
                    let result = fs::symlink_metadata(&entry.source).and_then(|meta| {
                        if (meta.dev(), meta.ino()) != entry.identity || !meta.is_dir() {
                            return Err(std::io::Error::other("Source folder changed; kept"));
                        }
                        fs::remove_dir(&entry.source)
                    });
                    if let Err(error) = result {
                        // Ignored/conflicting files and newly created files must stay at the source.
                        record.source_dir_removed = false;
                        let _ = self.record(job.id, index, record);
                        if error.kind() != std::io::ErrorKind::DirectoryNotEmpty {
                            let error = reconnect::io_error(error);
                            if self.park_disconnected(job.id, index, &error) {
                                requeue = true;
                                break;
                            }
                            had_error = true;
                            self.fail_entry(job.id, index, format!("Source folder kept: {error}"));
                        }
                    }
                }
            }
            if requeue {
                self.release_worker(job.id);
                continue;
            }
            self.date_directories(job.id);
            self.update(job.id, |j| {
                directories::finish(j);
                j.resume_pending = false;
                for entry in &mut j.entries {
                    entry.resume_checking = false;
                }
                if j.cancel {
                    j.state = TransferState::Cancelled;
                    for entry in &mut j.entries {
                        if !terminal(&entry.state) && entry.state != TransferState::Skipped {
                            entry.state = TransferState::Cancelled;
                        }
                    }
                } else {
                    // Une reprise partielle ne doit pas masquer les erreurs des lignes non réactivées.
                    j.state = if had_error
                        || j.entries
                            .iter()
                            .any(|entry| entry.state == TransferState::Error)
                    {
                        TransferState::Error
                    } else if j
                        .entries
                        .iter()
                        .any(|e| e.cancel || e.state == TransferState::Cancelled)
                    {
                        TransferState::Cancelled
                    } else {
                        TransferState::Done
                    };
                    if j.state == TransferState::Done {
                        j.recovery = false;
                    }
                }
            });
            let _finalization = completion::Activity::new(self.clone(), false);
            self.release_worker(job.id);
            if let Err(error) = self.prune_hidden_jobs().and_then(|_| self.save()) {
                self.update(job.id, |j| {
                    j.state = TransferState::Error;
                    j.error = error;
                });
            }
        }
    }
    /// Un manque de place n’arrête que ce qui allait être écrit : une ligne en pause ou en conflit
    /// n’a pas été comptée et garde son état, son lot étant contrôlé de nouveau à son tour.
    fn refuse_space(&self, id: u64, error: String) {
        let mut state = self.shared.state.lock().unwrap();
        let Some(position) = state.job_position(id) else {
            return;
        };
        let job = &state.jobs[position];
        let parked = job
            .entries
            .iter()
            .map(|entry| {
                entry.pending()
                    && (entry.state == TransferState::Conflict || !state.row_ready(job, entry))
            })
            .collect::<Vec<_>>();
        let partial = !job.cancel
            && (job.entries.iter().zip(&parked))
                .any(|(entry, parked)| *parked && entry.kind != "directory");
        let job = &mut state.jobs[position];
        let cancelled = job.cancel;
        for (entry, parked) in job.entries.iter_mut().zip(parked) {
            if terminal(&entry.state) || entry.state == TransferState::Skipped {
                continue;
            }
            // Les lignes gardées ont encore besoin de leurs dossiers.
            if partial && !entry.cancel && (parked || entry.kind == "directory") {
                continue;
            }
            let refused = !cancelled && !entry.cancel;
            entry.state = if refused {
                TransferState::Error
            } else {
                TransferState::Cancelled
            };
            entry.error = if refused {
                error.clone()
            } else {
                String::new()
            };
        }
        if partial {
            if let Some(left) = row_queue::remaining(&mut state, id) {
                state.jobs[position].set_state(left);
            }
            return;
        }
        job.state = if cancelled {
            TransferState::Cancelled
        } else {
            TransferState::Error
        };
        job.error = if cancelled { String::new() } else { error };
    }
    /// Écrire dans un dossier change sa date : la rétablir une fois son contenu en place.
    fn date_directories(&self, id: u64) {
        let folders = {
            let state = self.shared.state.lock().unwrap();
            let Some(position) = state.job_position(id) else {
                return;
            };
            state.jobs[position]
                .entries
                .iter()
                .filter(|entry| entry.kind == "directory")
                .filter_map(|entry| {
                    let record = entry.undo.as_ref().filter(|record| !record.reverted)?;
                    Some((
                        entry.destination.clone(),
                        record.result.clone()?,
                        record.folder_date?,
                    ))
                })
                .collect::<Vec<_>>()
        };
        for (path, stamp, date) in folders {
            stamp.date_directory(&path, date);
        }
    }
    /// Une ligne en échec porte toujours son message et son état : elle ne reste jamais affichée OK.
    fn fail_entry(&self, id: u64, index: usize, error: String) {
        self.update_entry(id, index, |entry| {
            entry.state = TransferState::Error;
            entry.error = error;
        });
    }
    /// Donne la réponse au conflit d’une ligne : décision ponctuelle, puis politique du lot.
    /// `None` met la ligne de côté : le travailleur et son disque servent les autres fichiers,
    /// et la réponse de l’utilisateur la remettra en attente.
    fn conflict(&self, id: u64, index: usize) -> Result<Option<String>, String> {
        let mut state = self.shared.state.lock().unwrap();
        let position = state.job_position(id).ok_or("Operation absent")?;
        let job = &mut state.jobs[position];
        if job.cancel || job.entries[index].cancel {
            return Err("Canceled".into());
        }
        if let Some(action) = job.resolutions.get(&index) {
            return Ok(Some(action.clone()));
        }
        match job.policy.as_str() {
            "ask" => {
                if let Some(entry) = job.entry_mut(index) {
                    entry.state = TransferState::Conflict;
                }
                Ok(None)
            }
            "newer" => {
                let (source, destination) = (
                    job.entries[index].source.clone(),
                    job.entries[index].destination.clone(),
                );
                drop(state);
                conflicts::newer(&source, &destination).map(|action| Some(action.to_owned()))
            }
            policy => Ok(Some(policy.to_owned())),
        }
    }
    /// Un saut demandé reste valable même si le fichier gênant a disparu entre-temps.
    fn skip_requested(&self, id: u64, index: usize) -> bool {
        let state = self.shared.state.lock().unwrap();
        state
            .job_position(id)
            .and_then(|position| state.jobs[position].resolutions.get(&index))
            .is_some_and(|action| action == "skip")
    }
    /// Garde les octets déjà copiés et rend la ligne à la file. Sans point de reprise possible
    /// (services distants), le temporaire est retiré et ce fichier repartira du début.
    fn yield_copy(
        &self,
        (id, index): (u64, usize),
        effective: &Entry,
        output: &fs::File,
        mut record: undo::Record,
        (total, hash): (u64, &md5::Context),
        mut cleanup: reconnect::CopyTemp,
    ) -> Result<EntryOutcome, String> {
        let kept = record.resume.is_some();
        if kept {
            // Retirer la fin du dernier bloc interrompu, ou matérialiser un trou final.
            output.set_len(total).map_err(reconnect::io_error)?;
            self.save_copy_point((id, index), effective, output, &mut record, total, hash)?;
            cleanup.keep();
        }
        drop(cleanup);
        self.update_entry(id, index, |entry| {
            entry.state = TransferState::Waiting;
            entry.verified = 0;
            if !kept {
                entry.copied = 0;
                entry.undo = None;
            }
        });
        self.save()?;
        Ok(EntryOutcome::Yielded)
    }
    /// Prépare et journalise une copie dans un fichier privé sur le disque cible.
    /// Le résultat est publié après les vérifications ; en mode déplacement,
    /// l’original n’est supprimé qu’après publication et contrôle de son identité.
    fn copy_entry(
        &self,
        id: u64,
        index: usize,
        entry: &Entry,
        moving: bool,
        verify_md5: bool,
    ) -> Result<EntryOutcome, String> {
        reconnect::clear_io();
        self.check_connection(id)?;
        let io = reconnect::io_error;
        self.checkpoint_or_yield(id, index)?;
        safe_parents(&entry.destination)?;
        let properties = self.capture_properties(id, &entry.source);
        if properties.is_some() {
            self.update_entry(id, index, |entry| entry.properties = None);
        }
        if moving
            && properties
                .as_ref()
                .is_some_and(|snapshot| !snapshot.complete())
        {
            self.report_properties(id, index, properties.as_ref().unwrap(), &entry.source);
            return Err("Move stopped: source properties cannot be verified; original kept".into());
        }
        if entry.kind == "directory" {
            if moving && !verify_md5 {
                if let Some(outcome) = self.rename_tree(id, index)? {
                    return Ok(outcome);
                }
            }
            // Comme pour les fichiers et les liens, l’identité du dossier doit encore correspondre à l’analyse.
            let source = fs::symlink_metadata(&entry.source)
                .map_err(|error| format!("Source folder {}: {error}", entry.source.display()))?;
            if source_kind(&source) != Some("directory")
                || (source.dev(), source.ino()) != entry.identity
            {
                return Err("Source folder was replaced; kept".into());
            }
            match fs::symlink_metadata(&entry.destination) {
                Ok(meta) => {
                    if !meta.is_dir() || meta.file_type().is_symlink() {
                        return Err("The target folder is occupied by a file or link".into());
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let temp = undo::private_directory(
                        entry.destination.parent().ok_or("Parent folder missing")?,
                        "dir",
                    )?;
                    let stamp = undo::Stamp::read(&temp)?;
                    // Le nettoyage ne doit jamais retirer un dossier arrivé à la place du nôtre.
                    let cleanup = Temp::new(temp.clone(), stamp.clone());
                    // Régler les droits avant la publication : le dossier n’apparaît jamais à moitié préparé.
                    use std::os::unix::fs::PermissionsExt;
                    let directory = fs::File::open(&temp).map_err(io)?;
                    let mut folder_date = None;
                    if !fast_move::descriptor_is_kio_fuse(&directory) {
                        // Reprendre les droits de la source sans jamais les élargir au groupe ni aux
                        // autres. Le propriétaire garde l’accès nécessaire pour y copier la suite.
                        // Un dossier partagé transmet son groupe par setgid : garder ce bit hérité.
                        let inherited = directory.metadata().map_err(io)?.mode() & 0o2000;
                        directory
                            .set_permissions(fs::Permissions::from_mode(
                                source.mode() & 0o777 | 0o700 | inherited,
                            ))
                            .map_err(io)?;
                        if let Ok(original) = fs::File::open(&entry.source) {
                            properties::copy_user_attributes(&original, &directory);
                        }
                        folder_date = Some((source.mtime(), source.mtime_nsec()));
                    }
                    let mut record = undo::Record {
                        staging: Some(temp.clone()),
                        staging_stamp: Some(stamp.clone()),
                        result: Some(stamp),
                        folder_date,
                        ..Default::default()
                    };
                    self.record(id, index, record.clone())?;
                    self.checkpoint_entry(id, index)?;
                    cleanup.check()?;
                    publish_new_with(&temp, &entry.destination, |meta| {
                        record.result = Some(
                            undo::Stamp::from_metadata(&entry.destination, meta)
                                .map_err(std::io::Error::other)?,
                        );
                        self.record(id, index, record.clone())
                            .map_err(std::io::Error::other)
                    })
                    .map_err(io)?;
                }
                Err(error) => return Err(error.to_string()),
            }
            if let Some(snapshot) = &properties {
                if !self.report_properties(id, index, snapshot, &entry.destination) && moving {
                    return Err(
                        "Source folder kept: properties differ or cannot be verified".into(),
                    );
                }
            }
            self.update_entry(id, index, |entry| entry.state = TransferState::Running);
            return Ok(EntryOutcome::Complete);
        }
        let fast = moving
            && !verify_md5
            && self
                .shared
                .state
                .lock()
                .unwrap()
                .jobs
                .iter()
                .find(|job| job.id == id)
                .is_some_and(|job| job.fast_move);
        if fast {
            let result = self.rename_entry(id, index, entry);
            if matches!(result, Ok(EntryOutcome::Complete)) {
                if let Some(snapshot) = &properties {
                    self.report_properties(id, index, snapshot, &entry.destination);
                }
            }
            return result;
        }
        let mut destination = entry.destination.clone();
        let prior = entry.undo.as_ref().filter(|record| record.resume.is_some());
        let mut replace = prior
            .and_then(|record| record.resume.as_ref())
            .is_some_and(|point| point.replace);
        let mut renamed = false;
        if prior.is_none()
            && (fs::symlink_metadata(&destination).is_ok() || self.skip_requested(id, index))
        {
            let Some(action) = self.conflict(id, index)? else {
                return Ok(EntryOutcome::Undecided);
            };
            match action.as_str() {
                "skip" => {
                    self.update_entry(id, index, |entry| entry.state = TransferState::Skipped);
                    return Ok(EntryOutcome::Complete);
                }
                "replace" => {
                    replace = true;
                }
                "rename" => {
                    destination = self.available_queued_name(id, index, &destination)?;
                    renamed = true;
                }
                _ => unreachable!(),
            }
        }
        self.checkpoint_or_yield(id, index)?;
        loop {
            self.reserve_destination(id, index, &destination)?;
            // Le voisin attendu peut avoir publié ce suffixe pendant l’attente : en choisir un autre.
            if renamed && fs::symlink_metadata(&destination).is_ok() {
                destination = self.available_queued_name(id, index, &entry.destination)?;
                continue;
            }
            break;
        }
        let parent = destination
            .parent()
            .ok_or("Destination has no parent folder")?;
        let mut effective = entry.clone();
        effective.destination = destination.clone();
        // Recontrôler le fichier juste avant son allocation : d’autres logiciels peuvent remplir le disque.
        self.check_file_space(id, index, &effective)?;
        let origin_stamp = undo::Stamp::read(&entry.source)?;
        let (temp, mut output, resumed, mut record, mut undo_hash, mut total) = if prior.is_some() {
            let resumed = self.open_partial(id, index, &effective)?;
            (
                resumed.path,
                resumed.output,
                Some((resumed.source, resumed.metadata)),
                resumed.record,
                resumed.hash,
                resumed.bytes,
            )
        } else {
            let (temp, output) = self.create_staging(id, index, &destination)?;
            let record = undo::Record {
                source_stamp: Some(origin_stamp),
                staging: Some(temp.clone()),
                staging_stamp: Some(undo::Stamp::from_metadata(
                    &temp,
                    &output.metadata().map_err(io)?,
                )?),
                ..Default::default()
            };
            (temp, output, None, record, md5::Context::new(), 0)
        };
        // Une validation de reprise refusée n’atteint pas ce garde : le préfixe est alors conservé pour récupération.
        let mut cleanup = reconnect::CopyTemp::new(
            self.clone(),
            id,
            temp.clone(),
            record
                .staging_stamp
                .clone()
                .ok_or("Missing temporary file identity")?,
        );
        // KIO Fuse charge autrement l’ancien contenu avant la première écriture ; ce fichier vient d’être créé exclusivement.
        // Fixer sa taille à zéro initialise explicitement son cache, sans relire un fichier FTP vide.
        let output_is_kio = fast_move::descriptor_is_kio_fuse(&output);
        if prior.is_none() && output_is_kio {
            output.set_len(0).map_err(io)?;
        }
        if record.source_stamp.is_none() {
            record.source_stamp = Some(undo::Stamp::read(&entry.source)?);
        }
        self.set_destination(id, index, &destination);
        let resume_enabled = self
            .shared
            .state
            .lock()
            .unwrap()
            .jobs
            .iter()
            .find(|job| job.id == id)
            .is_some_and(|job| job.resume_enabled);
        // Le point initial ne promet aucun octet : l’écrire avec l’identité du temporaire évite
        // un second enregistrement et deux synchronisations du disque cible par fichier.
        let initial_point =
            entry.kind == "file" && (resume_enabled || !output_is_kio) && record.resume.is_none();
        if initial_point {
            record.resume = Some(resume::Point::initial(&effective, replace)?);
        }
        // Rien n’est encore publié ni remplacé : le prochain enregistrement durable couvre celui-ci.
        self.update_entry(id, index, |entry| entry.undo = Some(record.clone()));
        self.save_deferred()?;
        let source_metadata;
        if entry.kind == "link" {
            source_metadata = fs::symlink_metadata(&entry.source).map_err(io)?;
            if (source_metadata.dev(), source_metadata.ino()) != entry.identity {
                return Err("Source was replaced; kept".into());
            }
            let link = fs::read_link(&entry.source).map_err(io)?;
            drop(output);
            cleanup.check()?;
            fs::remove_file(&temp).map_err(io)?;
            symlink(link, &temp).map_err(io)?;
            let stamp = undo::Stamp::read(&temp)?;
            cleanup.set_identity(stamp.clone());
            record.staging_stamp = Some(stamp);
            self.record(id, index, record.clone())?;
        } else {
            // Linux O_NOFOLLOW: a source swapped for a symlink is never followed.
            let (mut source, meta) = if let Some(resumed) = resumed {
                resumed
            } else {
                let source = OpenOptions::new()
                    .read(true)
                    .custom_flags(0x20000 | 0x800)
                    .open(&entry.source)
                    .map_err(io)?;
                let meta = source.metadata().map_err(io)?;
                (source, meta)
            };
            if (meta.dev(), meta.ino()) != entry.identity {
                return Err("Source was replaced; kept".into());
            }
            source_metadata = meta.clone();
            if !meta.is_file() {
                return Err("The source is no longer a regular file".into());
            }
            // La source peut avoir changé de taille pendant son attente, avant l’ouverture effective.
            self.update_entry(id, index, |entry| entry.size = meta.len());
            if initial_point {
                let current = fs::symlink_metadata(&entry.source).map_err(io)?;
                if !same_version(&meta, &current)
                    || (meta.ctime(), meta.ctime_nsec()) != (current.ctime(), current.ctime_nsec())
                {
                    return Err("Source changed before the first checkpoint".into());
                }
                if let Some(point) = &record.resume {
                    point.environment(&effective)?;
                }
            }
            let mut saved = total;
            let mut point_clock = std::time::Instant::now();
            let mut connection_check = std::time::Instant::now();
            let mut buffer = copy_buffer(meta.len().saturating_sub(total));
            // Garder les zones creuses d’une image disque au lieu d’allouer leurs zéros.
            let sparse = !output_is_kio && meta.blocks().saturating_mul(512) < meta.len();
            let mut yielded = false;
            'copy: loop {
                match self.checkpoint_or_yield(id, index) {
                    Err(error) if error == YIELDED => {
                        yielded = true;
                        break;
                    }
                    result => result?,
                }
                if connection_check.elapsed() >= std::time::Duration::from_millis(500) {
                    self.check_connection(id)?;
                    connection_check = std::time::Instant::now();
                }
                let count = source.read(&mut buffer).map_err(io)?;
                if count == 0 {
                    break;
                }
                // Une source alimentée en continu ne doit pas prolonger indéfiniment la copie.
                if total.saturating_add(count as u64) > meta.len() {
                    return Err("Source changed during copying".into());
                }
                // Fractionner le tampon permet les très faibles débits sans retarder les commandes.
                let mut written = 0;
                let hole = sparse && buffer[..count].iter().all(|byte| *byte == 0);
                while written < count {
                    let budget = match self.transfer_budget(id, index, count - written) {
                        Err(error) if error == YIELDED => {
                            yielded = true;
                            break 'copy;
                        }
                        result => result?,
                    };
                    if hole {
                        use std::io::Seek;
                        output
                            .seek(std::io::SeekFrom::Current(budget as i64))
                            .map_err(io)?;
                    } else {
                        output
                            .write_all(&buffer[written..written + budget])
                            .map_err(io)?;
                    }
                    written += budget;
                    self.progress(id, index, snapshot::Counter::Copied, total + written as u64);
                }
                undo_hash.consume(&buffer[..count]);
                total += count as u64;
                if record.resume.is_some() && resume::due(total, saved, point_clock) {
                    if sparse {
                        // Un point de reprise exige un fichier au moins aussi long que ses octets validés.
                        output.set_len(total).map_err(io)?;
                    }
                    self.save_copy_point(
                        (id, index),
                        &effective,
                        &output,
                        &mut record,
                        total,
                        &undo_hash,
                    )?;
                    saved = total;
                    point_clock = std::time::Instant::now();
                }
            }
            if yielded {
                return self.yield_copy(
                    (id, index),
                    &effective,
                    &output,
                    record,
                    (total, &undo_hash),
                    cleanup,
                );
            }
            if total != meta.len() || !same_version(&meta, &source.metadata().map_err(io)?) {
                return Err("Source changed during copying".into());
            }
            if sparse {
                output.set_len(total).map_err(io)?;
            }
            // Les services KIO n’offrent pas tous chmod/utime ; le contenu est transmis avec leurs droits et dates par défaut.
            if !output_is_kio {
                use std::os::unix::fs::PermissionsExt;
                // Avant les droits : une copie en lecture seule n’accepterait plus d’attribut.
                properties::copy_user_attributes(&source, &output);
                let mode = copied_mode(&meta, &output.metadata().map_err(io)?, moving);
                output
                    .set_permissions(fs::Permissions::from_mode(mode))
                    .map_err(io)?;
                if let Ok(modified) = meta.modified() {
                    output
                        .set_times(fs::FileTimes::new().set_modified(modified))
                        .map_err(io)?;
                }
            }
            // Un seul acquittement final couvre données, permissions et dates avant le journal.
            if record.resume.is_some() && total - saved >= resume::FINAL_POINT_BYTES {
                self.save_copy_point(
                    (id, index),
                    &effective,
                    &output,
                    &mut record,
                    total,
                    &undo_hash,
                )?;
            } else {
                output.sync_all().map_err(io)?;
            }
            record.digest = Some(format!("{:x}", undo_hash.clone().finalize()));
            // La source et le temporaire sont relus avant publication, et donc avant suppression de la source.
            if verify_md5 {
                self.update_entry(id, index, |entry| entry.state = TransferState::Verifying);
                let comparison = compare_md5(&entry.source, &temp, &source_metadata, |read| {
                    self.checkpoint_or_yield(id, index)?;
                    self.progress(id, index, snapshot::Counter::Verified, read);
                    Ok(())
                });
                let comparison = match comparison {
                    Err(error) if error == YIELDED => {
                        record.digest = None;
                        return self.yield_copy(
                            (id, index),
                            &effective,
                            &output,
                            record,
                            (total, &undo_hash),
                            cleanup,
                        );
                    }
                    result => result?,
                };
                self.update_entry(id, index, |entry| {
                    entry.md5_source = Some(comparison.0.clone());
                    entry.md5_destination = Some(comparison.1.clone());
                });
                if comparison.0 != comparison.1 {
                    return Err(format!("MD5 mismatch: source {}, destination {}. The original and the existing destination were kept", comparison.0, comparison.1));
                }
            }
        }
        self.checkpoint_entry(id, index)?;
        self.check_connection(id)?;
        safe_parents(&destination)?;
        if let Some(point) = &record.resume {
            point.environment(&effective)?;
        }
        if let Some(snapshot) = &properties {
            if !self.report_properties(id, index, snapshot, &temp) && moving {
                return Err(
                    "Move stopped: properties differ or cannot be verified; original kept".into(),
                );
            }
        }
        // La pause, le MD5 et les contrôles de propriétés ont pu laisser la source évoluer.
        verify_source(&entry.source, &source_metadata)?;
        let staged_metadata = cleanup.check()?;
        record.resume = None;
        record.source_stamp = Some(undo::Stamp::read(&entry.source)?);
        record.result = Some(undo::Stamp::from_metadata(&temp, &staged_metadata)?);
        if replace {
            let newer = self
                .shared
                .state
                .lock()
                .unwrap()
                .jobs
                .iter()
                .find(|job| job.id == id)
                .is_some_and(|job| job.policy == "newer");
            if newer && conflicts::newer(&entry.source, &destination)? != "replace" {
                return Err("Destination is no longer older; kept".into());
            }
            self.protect_fast_result(id, index, &destination)?;
            let meta = fs::symlink_metadata(&destination).map_err(io)?;
            if meta.is_dir() {
                return Err("A folder cannot be replaced with a file".into());
            }
            let backup_dir = undo::private_directory(parent, "undo")?;
            record.backup = Some(backup_dir.join("original"));
            record.original = Some(undo::Stamp::read(&destination)?);
        }
        // Le journal précède le renommage de l’ancienne destination afin qu’un arrêt reste récupérable.
        self.record(id, index, record.clone())?;
        if let Some(backup) = record.backup.clone() {
            if !record.original.as_ref().unwrap().matches(&destination) {
                return Err("Destination changed before replacement; kept".into());
            }
            publish_new_with(&destination, &backup, |meta| {
                record.original =
                    Some(undo::Stamp::from_metadata(&backup, meta).map_err(std::io::Error::other)?);
                self.record(id, index, record.clone())
                    .map_err(std::io::Error::other)
            })
            .map_err(io)?;
            let backed_up = fs::symlink_metadata(&backup).map_err(io)?;
            // Sauvegarde et temporaire partagent ce parent : réutiliser le montage déjà identifié sur le descripteur.
            record.remember_backup_version(&backup, &backed_up, !output_is_kio, || {
                self.checkpoint_entry(id, index)
            })?;
            self.record(id, index, record.clone())?;
            sync_directory(backup.parent().unwrap()).map_err(io)?;
            sync_directory(parent).map_err(io)?;
        }
        // Recontrôler après la sauvegarde et l’écriture du journal, juste avant publication.
        let publication = verify_source(&entry.source, &source_metadata).and_then(|()| {
            // La sauvegarde du journal et d’une ancienne destination a pu laisser le nom évoluer.
            cleanup.check_version(&staged_metadata)?;
            publish_new_with(&temp, &destination, |meta| {
                record.result = Some(
                    undo::Stamp::from_metadata(&destination, meta)
                        .map_err(std::io::Error::other)?,
                );
                self.record(id, index, record.clone())
                    .map_err(std::io::Error::other)
            })
            .map_err(|error| format!("Publishing the copy failed (destination kept): {error}"))
        });
        if let Err(error) = publication {
            if let Some(backup) = record.backup.clone() {
                let _ = publish_new_with(&backup, &destination, |meta| {
                    record.original = Some(
                        undo::Stamp::from_metadata(&destination, meta)
                            .map_err(std::io::Error::other)?,
                    );
                    self.record(id, index, record.clone())
                        .map_err(std::io::Error::other)
                });
            }
            return Err(error);
        }
        drop(cleanup);
        self.set_destination(id, index, &destination);
        if let Some(snapshot) = &properties {
            if !self.report_properties(id, index, snapshot, &destination) && moving {
                return Err("Copy created; original kept: properties differ or cannot be verified after publication".into());
            }
        }
        if moving {
            // The new name must be durable before we remove the only original.
            sync_directory(parent)
                .map_err(|e| format!("Copy created; the original was kept because the destination folder could not be synchronized: {e}"))?;
            record.source_removed = true;
            self.record(id, index, record.clone())?;
            remove_original(&entry.source, &source_metadata)?;
        }
        self.update_entry(id, index, |entry| {
            entry.destination = destination;
            entry.state = TransferState::Done;
            entry.interrupted = false;
            entry.resume_checking = false;
        });
        if moving || replace {
            self.save()?;
        } else {
            // La publication est déjà journalisée et la source intacte ; la fin du lot reste durable.
            self.save_deferred()?;
        }
        Ok(EntryOutcome::Complete)
    }
}
/// Le calcul des dossiers parcourt tout le lot : l’espacer selon sa propre durée le borne à
/// environ un vingtième du temps, tout en restant immédiat dans les lots courants.
#[derive(Default)]
struct FolderPace {
    last: Option<(std::time::Instant, std::time::Duration)>,
}
impl FolderPace {
    fn run(&mut self, refresh: impl FnOnce()) {
        if self
            .last
            .is_some_and(|(end, cost)| end.elapsed() < cost * 20)
        {
            return;
        }
        let start = std::time::Instant::now();
        refresh();
        self.last = Some((std::time::Instant::now(), start.elapsed()));
    }
}
/// État de pause/annulation sous le verrou : aucune E/S ni attente ici.
fn checkpoint_ready(state: &State, id: u64, index: Option<usize>) -> Result<bool, String> {
    let job = &state.jobs[state.job_position(id).ok_or("Canceled")?];
    let entry = match index {
        Some(index) => Some(job.entries.get(index).ok_or("Canceled")?),
        None => None,
    };
    if job.cancel || entry.is_some_and(|entry| entry.cancel) {
        return Err("Canceled".into());
    }
    Ok(match entry {
        Some(entry) => state.row_ready(job, entry),
        None => state.job_ready(job),
    })
}
/// Tampon de copie ; la taille maximale reste commune aux copies locales et distantes.
/// Un exécutable setuid ou setgid ne doit pas gagner les droits de la personne qui le copie.
/// Comme `mv`, seul un déplacement gardant propriétaire et groupe conserve ces bits.
fn copied_mode(source: &fs::Metadata, target: &fs::Metadata, moving: bool) -> u32 {
    let same_owner = (source.uid(), source.gid()) == (target.uid(), target.gid());
    source.mode() & if moving && same_owner { 0o7777 } else { 0o777 }
}
fn copy_buffer(remaining: u64) -> Vec<u8> {
    io_buffer(remaining, 64 * 1024)
}
/// Allocation commune aux copies, calculs MD5 et contrôles de reprise.
fn io_buffer(remaining: u64, maximum: usize) -> Vec<u8> {
    // Un tampon vide ferait passer read([]) pour une fin de fichier sans lecture réelle.
    vec![0; remaining.clamp(1, maximum as u64) as usize]
}

/// Tri commun à la préparation et à l’aperçu ; conserve l’ordre lexical des noms.
fn sort_children(children: &mut [fs::DirEntry]) {
    // Un seul nom créé par élément, sans cache si l'ordre est déjà monotone.
    if children.len() < 2 || children.is_sorted_by_key(|entry| entry.file_name()) {
        return;
    }
    // Strictement décroissant : des noms égaux doivent conserver leur ordre initial.
    if children
        .iter()
        .map(|entry| entry.file_name())
        .is_sorted_by(|left, right| left > right)
    {
        children.reverse();
    } else {
        children.sort_by_cached_key(|entry| entry.file_name());
    }
}

/// Classe les types réellement pris en charge, sans déduire le type depuis le nom ou la cible d’un lien.
fn source_kind(metadata: &fs::Metadata) -> Option<&'static str> {
    if metadata.file_type().is_symlink() {
        Some("link")
    } else if metadata.is_dir() {
        Some("directory")
    } else if metadata.is_file() {
        Some("file")
    } else {
        None
    }
}
/// Compare identité, taille, mtime, ctime et type, dans la précision du système de fichiers.
/// Ctime complète mtime si cette dernière a été rétablie ; ce n’est pas un instantané.
fn same_version(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
        && a.len() == b.len()
        && a.modified().ok() == b.modified().ok()
        && (a.ctime(), a.ctime_nsec()) == (b.ctime(), b.ctime_nsec())
        && a.file_type() == b.file_type()
}
/// Contrôle le chemin en plus du descripteur ouvert : une substitution externe reste détectée.
fn verify_source(path: &Path, expected: &fs::Metadata) -> Result<(), String> {
    let current = fs::symlink_metadata(path).map_err(reconnect::io_error)?;
    if !same_version(expected, &current) {
        return Err("Source changed during copying".into());
    }
    Ok(())
}
/// Lit un fichier ordinaire par blocs, signale la progression et vérifie
/// que sa version reste stable avant et après le calcul.
fn md5_file(
    path: &Path,
    expected: Option<&fs::Metadata>,
    mut progress: impl FnMut(u64) -> Result<(), String>,
) -> Result<String, String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(0x20000 | 0x800)
        .open(path)
        .map_err(|e| format!("MD5 reading: {}", reconnect::io_error(e)))?;
    let before = file.metadata().map_err(reconnect::io_error)?;
    if !before.is_file() || expected.is_some_and(|e| !same_version(e, &before)) {
        return Err("Source file changed before MD5 verification; original kept".into());
    }
    let mut hash = md5::Context::new();
    let mut buffer = io_buffer(before.len(), 1024 * 1024);
    let mut total = 0_u64;
    progress(0)?;
    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|e| format!("MD5 reading: {}", reconnect::io_error(e)))?;
        if n == 0 {
            break;
        }
        // Refuser une source qui grandit avant de traiter une quantité de données non prévue.
        let next = total
            .checked_add(n as u64)
            .filter(|next| *next <= before.len())
            .ok_or("File changed during MD5 verification; original kept")?;
        hash.consume(&buffer[..n]);
        total = next;
        progress(total)?;
    }
    let after = file.metadata().map_err(reconnect::io_error)?;
    if total != before.len() || !same_version(&before, &after) {
        return Err("File changed during MD5 verification; original kept".into());
    }
    Ok(format!("{:x}", hash.finalize()))
}
/// Calcule les deux empreintes et cumule la progression des deux relectures.
/// Recontrôle ensuite la source pour détecter un changement pendant la lecture cible.
fn compare_md5(
    source: &Path,
    destination: &Path,
    expected: &fs::Metadata,
    mut progress: impl FnMut(u64) -> Result<(), String>,
) -> Result<(String, String), String> {
    let source_hash = md5_file(source, Some(expected), &mut progress)?;
    let destination_hash = md5_file(destination, None, |read| {
        progress(expected.len().saturating_add(read))
    })?;
    let current = fs::symlink_metadata(source).map_err(reconnect::io_error)?;
    if !same_version(expected, &current) {
        return Err("Source file changed during MD5 verification; original kept".into());
    }
    Ok((source_hash, destination_hash))
}
/// Supprime la source d’un déplacement uniquement si elle correspond encore
/// aux métadonnées observées pendant la copie.
fn remove_original(path: &Path, expected: &fs::Metadata) -> Result<(), String> {
    let current = fs::symlink_metadata(path)
        .map_err(|e| format!("Copy created; the original could not be checked: {e}"))?;
    if !same_version(expected, &current) {
        return Err("Copy created; the source changed, so the original was kept".into());
    }
    fs::remove_file(path)
        .map_err(|e| format!("Copy created; the original could not be deleted: {e}"))
}
/// Synchronise strictement les dossiers locaux. KIO Fuse confirme les renommages par le protocole distant
/// et ne fournit pas fsyncdir ; seul ce type de montage vérifié sur descripteur utilise cette sémantique.
fn sync_directory(path: &Path) -> std::io::Result<()> {
    let directory = fs::File::open(path)?;
    if fast_move::descriptor_is_kio_fuse(&directory) {
        return Ok(());
    }
    directory.sync_all()
}

/// Publie un chemin avec renameat2(RENAME_NOREPLACE) : une destination apparue
/// entre-temps provoque une erreur au lieu d’être écrasée.
fn publish_new(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    unsafe extern "C" {
        /// Expose la primitive Linux/glibc utilisée pour la publication atomique sans écrasement.
        fn renameat2(
            oldfd: i32,
            oldpath: *const std::ffi::c_char,
            newfd: i32,
            newpath: *const std::ffi::c_char,
            flags: u32,
        ) -> i32;
    }
    let source = CString::new(source.as_os_str().as_bytes())?;
    let destination = CString::new(destination.as_os_str().as_bytes())?;
    // AT_FDCWD = -100, RENAME_NOREPLACE = 1 (Linux/glibc).
    if unsafe { renameat2(-100, source.as_ptr(), -100, destination.as_ptr(), 1) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}
/// Les publications journalisées peuvent adapter l’identité du résultat lors d’un repli SSHFS.
fn publish_new_with(
    source: &Path,
    destination: &Path,
    acknowledge: impl FnMut(&fs::Metadata) -> std::io::Result<()>,
) -> std::io::Result<()> {
    publication::publish(source, destination, acknowledge, publish_new)
}
/// Reconnaît les états sans travail de copie restant ; une restauration demandée
/// peut néanmoins être planifiée séparément.
fn terminal(state: &str) -> bool {
    TransferState::from_wire(state).is_some_and(TransferState::is_terminal)
}
/// Garde d’identité : seuls le fichier ou dossier effectivement créés peuvent être retirés.
struct Temp {
    path: PathBuf,
    stamp: undo::Stamp,
}
impl Temp {
    fn new(path: PathBuf, stamp: undo::Stamp) -> Self {
        Self { path, stamp }
    }
    /// La taille peut évoluer pendant la copie ; l’inode, le périphérique et le type restent les nôtres.
    fn check(&self) -> Result<fs::Metadata, String> {
        let metadata = fs::symlink_metadata(&self.path).map_err(reconnect::io_error)?;
        if !self.stamp.owns_metadata(&metadata) {
            return Err("Temporary file replaced; kept".into());
        }
        Ok(metadata)
    }
    /// Une attente du journal ne doit pas rendre valide une version devenue différente.
    fn check_version(&self, expected: &fs::Metadata) -> Result<(), String> {
        if !same_version(expected, &self.check()?) {
            return Err("Temporary file changed before finalization".into());
        }
        Ok(())
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        if self.path.as_os_str().is_empty() {
            return;
        }
        // Le chemin peut déjà avoir été publié : l’absence attendue ne construit aucun message d’erreur.
        if let Ok(metadata) = fs::symlink_metadata(&self.path) {
            if self.stamp.owns_metadata(&metadata) {
                if metadata.is_dir() {
                    let _ = fs::remove_dir(&self.path);
                } else {
                    let _ = fs::remove_file(&self.path);
                }
            }
        }
    }
}
/// Refuse les ancêtres qui sont des liens ou qui ne sont pas des dossiers.
/// Ce contrôle de chemins ne constitue pas une isolation contre les courses malveillantes.
fn safe_parents(path: &Path) -> Result<(), String> {
    let mut parent = path.parent();
    while let Some(p) = parent {
        let meta = fs::symlink_metadata(p)
            .map_err(|e| format!("{} : {}", p.display(), reconnect::io_error(e)))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!("Unsafe destination folder: {}", p.display()));
        }
        parent = p.parent();
    }
    Ok(())
}
/// Sépare le nom et son extension, y compris composée : `.tar.gz` ne doit pas être coupée.
fn split_name(name: &str) -> (&str, &str) {
    // Le point initial d’un fichier caché n’introduit pas une extension.
    let Some(dot) = name.rfind('.').filter(|dot| *dot > 0) else {
        return (name, "");
    };
    let dot = name[..dot]
        .rfind('.')
        .filter(|start| *start > 0 && name[*start..dot].eq_ignore_ascii_case(".tar"))
        .unwrap_or(dot);
    name.split_at(dot)
}
/// Cherche un nom libre en conservant l’extension ; la publication atomique
/// reste nécessaire car cette recherche ne réserve pas le nom.
fn available_name(path: &Path, reserved: impl Fn(&Path) -> bool) -> Result<PathBuf, String> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let (stem, extension) = split_name(&name);
    for n in 1u64.. {
        let candidate = path.with_file_name(format!("{stem} ({n}){extension}"));
        match fs::symlink_metadata(&candidate) {
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !reserved(&candidate) {
                    return Ok(candidate);
                }
            }
            // Un nom trop long ou un refus d’accès ne deviendra pas libre en changeant le compteur.
            Err(error) => {
                return Err(format!(
                    "Could not find an available name for the copy: {error}"
                ))
            }
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests;
