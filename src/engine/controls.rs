//! Commandes ciblées : sélection, pause/reprise, restauration globale et réactivation.
//! La réactivation prépare les lignes annulées après leur remise en état, sans
//! réécrire le journal ni recopier les fichiers voisins déjà terminés.

use super::*;
use std::collections::{HashMap, HashSet};

/// L’absence du champ conserve la commande historique « mettre en pause » ; une valeur fournie doit être booléenne.
pub(super) fn pause_value(value: &Value) -> Result<bool, String> {
    match value.get("paused") {
        None => Ok(true),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| "Invalid pause value: expected true or false".into()),
    }
}

// Expand directories while retaining stable journal/GUI entry indices.
/// Valide les identifiants et développe les dossiers en indices d’entrées stables.
/// Le booléen distingue la sélection d’un lot entier de celle de ses enfants.
pub(super) fn selection(
    state: &State,
    value: &Value,
) -> Result<HashMap<u64, (bool, HashSet<usize>)>, String> {
    let mut result = HashMap::new();
    let mut directories: HashMap<u64, HashSet<usize>> = HashMap::new();
    for id in value["jobs"].as_array().ok_or("Missing selection")? {
        let id = id.as_u64().ok_or("Invalid identifier")?;
        let job = state
            .jobs
            .get(state.job_position(id).ok_or("Operation not found")?)
            .ok_or("Operation not found")?;
        result
            .entry(id)
            .or_insert_with(|| (true, (0..job.entries.len()).collect()));
    }
    for row in value["entries"].as_array().ok_or("Missing selection")? {
        let id = row["job"].as_u64().ok_or("Missing operation")?;
        let index = row["index"]
            .as_u64()
            .and_then(|i| usize::try_from(i).ok())
            .ok_or("Invalid row")?;
        let job = state
            .jobs
            .get(state.job_position(id).ok_or("Operation not found")?)
            .ok_or("Operation not found")?;
        let entry = job.entries.get(index).ok_or("Row not found")?;
        let selected = &mut result
            .entry(id)
            .or_insert_with(|| (false, HashSet::new()))
            .1;
        selected.insert(index);
        if entry.kind == "directory" {
            directories.entry(id).or_default().insert(index);
        }
    }
    // Une seule traversée par lot, même si tous ses dossiers sont sélectionnés.
    // Les ancêtres source servent d’index ; la destination doit aussi appartenir au dossier.
    for (id, roots) in directories {
        let (whole, selected) = result.get_mut(&id).unwrap();
        if *whole {
            continue;
        }
        let job = &state.jobs[state.job_position(id).unwrap()];
        expand_directories(job, &roots, selected);
    }
    Ok(result)
}
/// Développe des indices déjà validés ; partagé par pause, réessai et annulations clavier.
pub(super) fn expand_directories(job: &Job, roots: &HashSet<usize>, selected: &mut HashSet<usize>) {
    if roots.is_empty() {
        return;
    }
    // Un seul dossier reste un simple test de préfixes, sans construire d’index.
    if roots.len() == 1 {
        let root = &job.entries[*roots.iter().next().unwrap()];
        selected.extend(job.entries.iter().enumerate().filter_map(|(index, entry)| {
            (entry.source.starts_with(&root.source)
                && entry.destination.starts_with(&root.destination))
            .then_some(index)
        }));
        return;
    }
    let mut targets: HashMap<&Path, Vec<&Path>> = HashMap::new();
    for index in roots {
        let entry = &job.entries[*index];
        targets
            .entry(&entry.source)
            .or_default()
            .push(&entry.destination);
    }
    selected.extend(job.entries.iter().enumerate().filter_map(|(index, entry)| {
        entry
            .source
            .ancestors()
            .any(|ancestor| {
                targets.get(ancestor).is_some_and(|destinations| {
                    destinations
                        .iter()
                        .any(|destination| entry.destination.starts_with(destination))
                })
            })
            .then_some(index)
    }));
}
/// Dossiers du lot contenant les lignes choisies, sans recopier leurs chemins ni comparer chaque paire.
fn parents(job: &Job, rows: &HashSet<usize>) -> HashSet<usize> {
    let mut directories: HashMap<&Path, Vec<usize>> = HashMap::new();
    for (index, entry) in job.entries.iter().enumerate() {
        if entry.kind == "directory" {
            directories.entry(&entry.source).or_default().push(index);
        }
    }
    let mut result = HashSet::new();
    for index in rows {
        let entry = &job.entries[*index];
        for source in entry.source.ancestors().skip(1) {
            for parent in directories.get(source).into_iter().flatten() {
                if entry
                    .destination
                    .starts_with(&job.entries[*parent].destination)
                {
                    result.insert(*parent);
                }
            }
        }
    }
    result
}
/// La source d’une ligne à relancer doit exister, garder son type et rester hors de sa destination.
fn retry_source(entry: &Entry) -> Result<fs::Metadata, String> {
    let meta = fs::symlink_metadata(&entry.source)
        .map_err(|e| format!("Cannot retry {}: {e}", entry.source.display()))?;
    if fast_move::invalid_alias(&entry.source, &entry.destination, meta.is_dir()) {
        return Err(
            "Retry refused: source and destination are identical or nested through their mounts"
                .into(),
        );
    }
    // Les indices et descendants décrivent l’ancien type ; refuser une reprise ambiguë plutôt que les réutiliser.
    if source_kind(&meta) != Some(entry.kind.as_str()) {
        return Err(format!(
            "The source type changed for {}. Add this source again as a new operation",
            entry.source.display()
        ));
    }
    Ok(meta)
}
impl Engine {
    /// Demande la restauration des lots journalisés, terminés ou non.
    /// Les anciens lots non restaurables sont comptés pour être signalés à l’interface.
    pub(super) fn undo_all(&self) -> Result<Value, String> {
        let skipped;
        {
            let mut state = self.shared.state.lock().unwrap();
            if state.jobs.iter().any(|j| j.state == TransferState::Undoing) {
                return Err("Restoration is already running; wait for it to finish".into());
            }
            skipped = state
                .jobs
                .iter()
                .filter(|j| !j.journaled && j.state != TransferState::Undone)
                .count();
            for job in &mut state.jobs {
                if !job.journaled || job.state == TransferState::Undone {
                    continue;
                }
                job.cancel = true;
                job.resume_pending = false;
                job.undo_requested = true;
                job.undo_entries = None;
                job.retry_entries = None;
                job.retry_all = false;
                if terminal(&job.state) || job.state == TransferState::Scanning {
                    job.state = TransferState::UndoWaiting;
                }
            }
        }
        self.save()?;
        self.shared.wake.notify_all();
        Ok(json!({"ok":true,"skipped_legacy":skipped}))
    }
    /// Applique pause, reprise ou réactivation à la sélection validée.
    /// La réactivation exige l’arrêt du lot et passe d’abord par sa remise en état.
    pub(super) fn control_selection(&self, value: &Value) -> Result<Value, String> {
        let retry = value["command"] == Command::RetrySelection.as_str();
        {
            let mut state = self.shared.state.lock().unwrap();
            let selected = selection(&state, value)?;
            // Une commande sans travail applicable ne doit pas reprendre les autres lots de la file.
            if selected.is_empty() {
                return Err("No row selected".into());
            }
            let applicable = selected.iter().any(|(id, (whole, indices))| {
                let job = state.jobs.iter().find(|job| job.id == *id).unwrap();
                if retry {
                    (*whole && job.state == TransferState::Cancelled)
                        || indices
                            .iter()
                            .any(|index| job.entries[*index].state == TransferState::Cancelled)
                } else {
                    !terminal(&job.state)
                        && (*whole
                            || indices.iter().any(|index| {
                                !terminal(&job.entries[*index].state)
                                    && job.entries[*index].state != TransferState::Skipped
                            }))
                }
            });
            if !applicable {
                return Err(if retry {
                    "No canceled rows to reactivate"
                } else {
                    "No active rows to pause or resume"
                }
                .into());
            }
            for (id, (whole, indices)) in &selected {
                let job = state.jobs.iter().find(|j| j.id == *id).unwrap();
                if job.undo_requested || job.state == TransferState::Undoing {
                    return Err("Restoration is running for this operation".into());
                }
                if retry
                    && ((*whole && job.state == TransferState::Cancelled)
                        || indices
                            .iter()
                            .any(|i| job.entries[*i].state == TransferState::Cancelled))
                {
                    if !job.journaled {
                        return Err("This older operation has no resume journal".into());
                    }
                    if state.active.contains_key(id) || !terminal(&job.state) {
                        return Err(
                            "Wait for the operation to finish before reactivating canceled rows"
                                .into(),
                        );
                    }
                }
            }
            // La même requête traite la sélection de lots et de fichiers, après validation de tous les indices.
            let paused = if retry { true } else { pause_value(value)? };
            // La file reste en pause : seules les lignes choisies avancent.
            let isolated = state.paused && (retry || !paused);
            for job in &mut state.jobs {
                let Some((whole, indices)) = selected.get(&job.id) else {
                    continue;
                };
                if retry {
                    let indices = indices
                        .iter()
                        .copied()
                        .filter(|i| job.entries[*i].state == TransferState::Cancelled)
                        .collect::<Vec<_>>();
                    if indices.is_empty() && !(*whole && job.state == TransferState::Cancelled) {
                        continue;
                    }
                    job.resumed = isolated && *whole;
                    for index in &indices {
                        job.entries[*index].resumed = isolated;
                    }
                    job.undo_entries = Some(
                        indices
                            .iter()
                            .copied()
                            .filter(|i| job.entries[*i].kind != "directory")
                            .collect(),
                    );
                    job.retry_entries = Some(indices);
                    job.retry_all = *whole;
                    job.undo_requested = true;
                    job.cancel = true;
                    job.resume_pending = false;
                    job.paused = false;
                    job.state = TransferState::UndoWaiting;
                } else {
                    if *whole {
                        job.paused = paused && !terminal(&job.state);
                    } else if !paused {
                        job.paused = false;
                    }
                    // Suspendre une ligne d’un lot repris laisse ses voisines avancer.
                    if *whole {
                        job.resumed = isolated;
                    }
                    let mut rows = indices.clone();
                    if !paused {
                        // Un fichier ne peut avancer sans le dossier qui doit le recevoir.
                        rows.extend(parents(job, indices));
                    }
                    for index in rows {
                        if !terminal(&job.entries[index].state) {
                            job.entries[index].paused = paused;
                            job.entries[index].resumed = isolated;
                        }
                    }
                }
            }
        }
        self.save()?;
        self.shared.wake.notify_all();
        Ok(json!({"ok":true}))
    }
    /// Relit les éléments que l’analyse n’avait pas pu ouvrir. Un succès remplace la ligne à son
    /// indice stable et ajoute son contenu ; un nouvel échec garde la ligne en erreur.
    fn rescan(&self, job: &mut Job, selected: &mut HashSet<usize>) -> Result<(), String> {
        let mut indices = selected
            .iter()
            .copied()
            .filter(|index| job.entries[*index].kind == UNSCANNED)
            .collect::<Vec<_>>();
        indices.sort_unstable();
        for index in indices {
            selected.remove(&index);
            let old = job.entries[index].clone();
            let mut found = Vec::new();
            if old.error != NAME_NOT_UTF8 {
                let scanned = self.scan_selected(
                    job.id,
                    &old.source,
                    &old.destination,
                    &mut found,
                    &job.exclusions,
                );
                if let Err(error) = scanned {
                    self.checkpoint(job.id)?;
                    found = vec![Entry::unscanned(&old.source, &old.destination, error)];
                }
            }
            let mut found = found.into_iter();
            let entry = &mut job.entries[index];
            match found.next() {
                Some(first) => *entry = first,
                // La restauration préparatoire a pu le marquer remis en état.
                None => entry.state = TransferState::Error,
            }
            entry.resumed = old.resumed;
            if entry.kind != UNSCANNED {
                selected.insert(index);
            }
            job.entries.extend(found.map(|mut entry| {
                entry.resumed = old.resumed;
                entry
            }));
        }
        Ok(())
    }
    /// Après restauration, remet les lignes annulées en attente et complète une analyse
    /// interrompue si le lot entier est réactivé. Préserve les journaux des voisins
    /// terminés et réactive les parents nécessaires dont la destination manque.
    pub(super) fn prepare_retry(&self, job: &mut Job) -> Result<(), String> {
        let mut selected: HashSet<usize> = job
            .retry_entries
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect();
        // A full cancellation may have interrupted the scan. Discover remaining
        // sources again without replacing the journal of already completed files.
        // Les demandes d’arrêt et de pause déjà présentes concernent l’essai restauré. Celles
        // reçues à partir d’ici concernent la relance et doivent survivre à sa préparation.
        let mut controls = Vec::new();
        self.update(job.id, |j| {
            j.cancel = false;
            j.paused = false;
            controls = j
                .entries
                .iter()
                .map(|e| (e.cancel, e.paused, e.hidden, e.resumed))
                .collect::<Vec<_>>();
        });
        if job.retry_all {
            let mut scanned = Vec::new();
            for source in &job.sources {
                match fs::symlink_metadata(source) {
                    Ok(_) => self.scan(
                        job.id,
                        source,
                        &job.destination
                            .join(source.file_name().ok_or("Invalid source")?),
                        &mut scanned,
                    )?,
                    Err(_)
                        if job.entries.iter().any(|entry| {
                            entry.source == *source && entry.state == TransferState::Done
                        }) => {}
                    Err(_) => {
                        self.check_connection(job.id)?;
                        // Déjà connue, sa ligne portera l’erreur ; sinon, la créer pour la signaler.
                        if !job.entries.iter().any(|entry| entry.source == *source) {
                            let name = source.file_name().ok_or("Invalid source")?;
                            let error = format!("Source not found for retry: {}", source.display());
                            scanned.push(Entry::unscanned(
                                source,
                                &job.destination.join(name),
                                error,
                            ));
                        }
                    }
                }
            }
            // Les indices existants et leurs journaux restent stables ; indexer les sources une seule fois.
            let keep = {
                let mut known = job
                    .entries
                    .iter()
                    .map(|entry| entry.source.as_path())
                    .collect::<HashSet<_>>();
                scanned
                    .iter()
                    .map(|entry| known.insert(entry.source.as_path()))
                    .collect::<Vec<_>>()
            };
            job.entries.extend(
                scanned
                    .into_iter()
                    .zip(keep)
                    .filter_map(|(entry, keep)| keep.then_some(entry)),
            );
        }
        self.rescan(job, &mut selected)?;
        let ancestors = parents(job, &selected);
        for index in ancestors {
            let entry = &job.entries[index];
            if (entry.state == TransferState::Error && entry.error.is_empty())
                || fs::symlink_metadata(&entry.destination)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                selected.insert(index);
            }
        }
        // Les dossiers recréés pour une ligne reprise seule avancent avec elle.
        let isolated = selected.iter().any(|index| job.entries[*index].resumed);
        for (index, entry) in job.entries.iter_mut().enumerate() {
            if !selected.contains(&index) {
                continue;
            }
            // Une source disparue ou remplacée ne concerne que sa ligne, jamais les autres du lot.
            let meta = match retry_source(entry) {
                Ok(meta) => Some(meta),
                Err(error) => {
                    self.check_connection(job.id)?;
                    entry.error = error;
                    None
                }
            };
            if let Some(meta) = &meta {
                entry.resumed |= isolated;
                entry.identity = (meta.dev(), meta.ino());
                entry.size = if entry.kind == "file" { meta.len() } else { 0 };
                entry.error.clear();
            }
            entry.copied = 0;
            entry.verified = 0;
            // La réactivation recommence une copie : aucun préfixe ni rapport de l’essai restauré n’est réutilisé.
            entry.interrupted = false;
            entry.resume_checking = false;
            entry.resume_checked = 0;
            entry.resumed_from = 0;
            entry.properties = None;
            entry.fast_move_check = None;
            entry.md5_source = None;
            entry.md5_destination = None;
            entry.cancel = false;
            entry.hidden = false;
            entry.paused = false;
            entry.state = if meta.is_some() {
                TransferState::Waiting
            } else {
                TransferState::Error
            };
            // Les journaux de fichiers ont été restaurés ; garder celui des dossiers encore utilisés protège leur provenance.
            if entry.kind != "directory" {
                entry.undo = None;
            }
        }
        job.cancel = false;
        job.paused = false;
        job.undo_requested = false;
        job.undo_entries = None;
        job.retry_entries = None;
        job.retry_all = false;
        // Une réponse ponctuelle donnée avant annulation ne vaut pas pour un nouveau conflit.
        job.resolutions.clear();
        // Sans rien à copier, finir tout de suite : une file en pause ne le ferait jamais.
        let failed = |entry: &Entry| entry.state == TransferState::Error;
        job.state = if job.entries.iter().any(failed) && !job.entries.iter().any(Entry::pending) {
            TransferState::Error
        } else {
            TransferState::Waiting
        };
        job.error.clear();
        job.recovery = false;
        job.disks = scheduling::disks_for_entries(&job.entries);
        job.paths = fast_move::reservations(&job.entries);
        job.destination_keys =
            fast_move::destination_keys(job.entries.iter().map(|e| e.destination.clone()));
        job.fast_move = job.paths.is_some()
            && fast_move::eligible_for_job(&job.entries, job.mode == "move", job.verify_md5);
        {
            let mut state = self.shared.state.lock().unwrap();
            if let Some(current) = state.jobs.iter_mut().find(|j| j.id == job.id) {
                // Un réglage de débit effectué pendant la préparation reste prioritaire.
                job.rate_limit = current.rate_limit;
                job.cancel = current.cancel;
                job.paused = current.paused;
                job.resumed = current.resumed;
                for ((entry, now), before) in
                    job.entries.iter_mut().zip(&current.entries).zip(&controls)
                {
                    // Chaque demande est comparée séparément : une pause ne ravive pas l’ancienne annulation.
                    let (cancel, paused, hidden, resumed) = before;
                    if now.resumed != *resumed {
                        entry.resumed = now.resumed;
                    }
                    if now.cancel != *cancel {
                        entry.cancel = now.cancel;
                    }
                    if now.paused != *paused {
                        entry.paused = now.paused;
                    }
                    if now.hidden != *hidden {
                        entry.hidden = now.hidden;
                    }
                }
                // Une remise en état demandée entre-temps retire la relance prévue.
                if current.undo_requested && current.retry_entries.is_none() {
                    job.undo_requested = true;
                    job.undo_entries = current.undo_entries.clone();
                    job.state = TransferState::UndoWaiting;
                }
                **current = job.clone();
            }
            state.row_layout = None;
        }
        self.shared.wake.notify_all();
        self.save()
    }
}
