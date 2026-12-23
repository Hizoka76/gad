//! Persistance du journal et orchestration des remises en état.
//! Le journal décrit les étapes avant les changements de fichiers pour permettre
//! une récupération après interruption ; le chargement ne relance jamais une copie.

use super::*;

/// Lot terminé et demandé, hors travailleur actif et restauration en attente.
fn discardable(
    job: &Job,
    active: &std::collections::HashMap<u64, Option<std::collections::BTreeSet<String>>>,
    selected: Option<&std::collections::HashSet<u64>>,
) -> bool {
    terminal(&job.state)
        && !active.contains_key(&job.id)
        && !job.undo_requested
        && selected.is_none_or(|ids| ids.contains(&job.id))
}

impl Engine {
    /// Résout le dossier XDG du journal Gad.
    pub fn desktop() -> Result<Self, String> {
        let data = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            // Comme Qt et les scripts d’installation, ignorer une valeur XDG vide ou relative.
            .filter(|path| path.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|home| home.is_absolute())
                    .map(|home| home.join(".local/share"))
            })
            .ok_or("User data folder missing")?;
        let path = data.join("gad/state.json");
        Self::persistent(path)
    }
    /// Charge les opérations et transforme celles interrompues en erreurs récupérables.
    /// Nettoie l’historique non conservé uniquement si ses sauvegardes peuvent être libérées.
    pub(super) fn persistent(path: PathBuf) -> Result<Self, String> {
        let (mut state, sequence) = journal::load(&path)?;
        let mut kept = vec![];
        let mut resume_ids = Vec::new();
        for mut job in state.jobs {
            // Une demande jamais validée n’est pas un transfert interrompu à reprendre.
            if job.start_required && !terminal(&job.state) && !job.cancel && !job.undo_requested {
                job.resume_pending = false;
                job.recovery = false;
                if job.state == TransferState::Scanning {
                    job.state = TransferState::Error;
                    job.error = "File preparation was interrupted. Add the sources again.".into();
                }
                kept.push(job);
                continue;
            }
            if !terminal(&job.state) {
                job.resume_pending = job.resume_enabled
                    && !job.cancel
                    && !job.undo_requested
                    && job.retry_entries.is_none()
                    && !job.entries.iter().any(|entry| {
                        !terminal(&entry.state)
                            && entry.undo.as_ref().is_some_and(|record| {
                                record.directory_move
                                    || record.source_dir_removed
                                    || record.source_removed
                                    || record.rename_move
                                    || record.backup.is_some()
                                    || (entry.kind != "directory"
                                        && record.result.is_some()
                                        && !resume::published(entry, record))
                            })
                    })
                    && !matches!(
                        job.state,
                        TransferState::Undoing | TransferState::UndoWaiting
                    );
                job.recovery = true;
                job.state = TransferState::Error;
                job.cancel = true;
                job.undo_requested = false;
                job.error = if job.resume_pending {
                    "Transfer interrupted on last shutdown. Resume is available from the context menu after verifying the partial file".into()
                } else {
                    "Transfer interrupted on last shutdown. Use Cancellation → Cancel, delete, and move back to restore".into()
                };
                for e in &mut job.entries {
                    if !terminal(&e.state) && e.state != TransferState::Skipped {
                        e.interrupted = true;
                        e.resume_checking = false;
                        e.resume_checked = 0;
                        e.state = TransferState::Error;
                    }
                }
            } else if !state.keep_history && !job.recovery {
                let result = job.entries.iter().try_for_each(undo::discard);
                if let Err(error) = result {
                    job.recovery = true;
                    job.state = TransferState::Error;
                    job.error = error;
                    kept.push(job);
                }
                continue;
            }
            if state.resume_interrupted
                && job.recovery
                && job.resume_pending
                && job.state == TransferState::Error
            {
                resume_ids.push(job.id);
            }
            kept.push(job);
        }
        state.jobs = kept;
        state.next_id = state
            .next_id
            .max(state.jobs.iter().map(|j| j.id).max().unwrap_or(0));
        let engine = Self::unstarted(state, Some(path));
        engine.initialize_history(sequence)?;
        for id in resume_ids {
            if let Err(error) = engine.resume_interrupted(&[id]) {
                engine.update(id, |job| job.error = format!("Resume not started: {error}"));
            }
        }
        Ok(engine)
    }
    /// L’étape initiale possède encore la seule poignée externe et peut échouer sans fuite.
    pub(super) fn initialize_history(&self, sequence: u64) -> Result<(), String> {
        self.shared.writer.lock().unwrap().sequence = sequence;
        self.save()?;
        self.start_workers();
        Ok(())
    }
    /// Persiste seulement les lots modifiés, sans réduire les frontières de durabilité.
    pub(super) fn save(&self) -> Result<(), String> {
        self.persist(false, true)
    }
    /// Réservé aux étapes qui n’autorisent aucune suppression ni aucun remplacement : leur
    /// enregistrement devient durable avec le prochain `save`, sans fsync supplémentaire.
    pub(super) fn save_deferred(&self) -> Result<(), String> {
        self.persist(false, false)
    }
    /// La fermeture produit aussi un instantané autonome, après l’arrêt des travailleurs.
    pub(super) fn checkpoint_history(&self) -> Result<(), String> {
        self.persist(true, true)
    }
    fn persist(&self, checkpoint: bool, durable: bool) -> Result<(), String> {
        let Some(path) = &self.shared.history_path else {
            return Ok(());
        };
        let mut writer = self
            .shared
            .writer
            .lock()
            .map_err(|_| "Journal lock unavailable")?;
        // Le verrou du moteur n’est pas conservé pendant fsync : sur un disque occupé, cette
        // attente figerait la fenêtre, qui prend le même verrou à chaque rafraîchissement.
        let pending = {
            let state = self
                .shared
                .state
                .lock()
                .map_err(|_| "Engine state unavailable")?;
            writer.capture(path, &state, checkpoint)?
        };
        match pending {
            Some(pending) => writer.commit(path, pending, durable),
            None if durable => writer.sync(path),
            None => Ok(()),
        }
    }
    /// Remplace une entrée à son indice stable et persiste immédiatement sa nouvelle étape.
    pub(super) fn store_entry(&self, id: u64, index: usize, entry: Entry) -> Result<(), String> {
        self.update_entry(id, index, |current| *current = entry);
        self.save()
    }
    /// Persiste le journal d’une entrée avant l’effet de fichier qui en dépend.
    pub(super) fn record(&self, id: u64, index: usize, record: undo::Record) -> Result<(), String> {
        self.update_entry(id, index, |entry| entry.undo = Some(record));
        self.save()
    }
    /// Libère les journaux des lots terminés sans supprimer leurs résultats finaux.
    pub(super) fn discard_history(&self) -> Result<(), String> {
        self.discard_jobs(None)
    }
    /// Nettoie uniquement les lots terminés sélectionnés, hors travailleurs actifs
    /// et restaurations demandées. Le verrou de maintenance protège leurs sauvegardes.
    pub(super) fn discard_jobs(
        &self,
        selected: Option<&std::collections::HashSet<u64>>,
    ) -> Result<(), String> {
        // Une annulation sans historique à retirer ne doit jamais attendre sa propre restauration.
        if selected.is_some_and(std::collections::HashSet::is_empty) {
            return Ok(());
        }
        let result = {
            // Le nettoyage et la restauration ne doivent pas libérer les mêmes sauvegardes en parallèle.
            let _maintenance = self.shared.maintenance.lock().unwrap();
            self.discard_locked(selected)
        };
        self.finish_deferred_cleanup();
        result
    }
    /// Commande de l’interface : ne jamais attendre une restauration, qui figerait la fenêtre.
    /// Les lots disparaissent aussitôt de la liste et leurs sauvegardes sont libérées ensuite.
    pub(super) fn discard_or_defer(
        &self,
        selected: Option<&std::collections::HashSet<u64>>,
    ) -> Result<(), String> {
        if selected.is_some_and(std::collections::HashSet::is_empty) {
            return Ok(());
        }
        if let Some(_maintenance) = self.try_maintenance() {
            return self.discard_locked(selected);
        }
        {
            let mut state = self.shared.state.lock().unwrap();
            let state = &mut *state;
            state.jobs.retain_mut(|job| {
                if !discardable(job, &state.active, selected) {
                    return true;
                }
                for entry in &mut job.entries {
                    entry.hidden = true;
                }
                // Une ligne en erreur resterait affichée malgré ses fichiers masqués.
                job.error.clear();
                // Sans ligne, il n’existe aucune sauvegarde à libérer.
                !job.entries.is_empty()
            });
        }
        self.shared
            .cleanup
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // La restauration a pu finir avant ce signal : personne d’autre ne le lirait alors.
        if let Some(_maintenance) = self.try_maintenance() {
            return self.discard_locked(selected);
        }
        self.save()
    }
    fn try_maintenance(&self) -> Option<std::sync::MutexGuard<'_, ()>> {
        match self.shared.maintenance.try_lock() {
            Ok(guard) => Some(guard),
            Err(std::sync::TryLockError::WouldBlock) => None,
            Err(std::sync::TryLockError::Poisoned(error)) => panic!("{error}"),
        }
    }
    /// À appeler après avoir rendu le verrou de maintenance.
    pub(super) fn finish_deferred_cleanup(&self) {
        if self
            .shared
            .cleanup
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            // Un refus reste affiché sur son lot, comme après un transfert.
            let _ = self.prune_hidden_jobs();
        }
    }
    fn discard_locked(
        &self,
        selected: Option<&std::collections::HashSet<u64>>,
    ) -> Result<(), String> {
        let completed = {
            let state = self.shared.state.lock().unwrap();
            state
                .jobs
                .iter()
                .filter(|job| discardable(job, &state.active, selected))
                .cloned()
                .collect::<Vec<_>>()
        };
        // Un lot inaccessible (volume démonté, sauvegarde modifiée) reste dans l’historique
        // pour un nettoyage ultérieur, sans empêcher celui des autres lots.
        let mut ids = std::collections::HashSet::new();
        let mut failures = Vec::new();
        for job in &completed {
            match job.entries.iter().try_for_each(undo::discard) {
                Ok(()) => {
                    ids.insert(job.id);
                }
                Err(error) => failures.push((job.id, error)),
            }
        }
        {
            let mut state = self.shared.state.lock().unwrap();
            state.jobs.retain(|j| !ids.contains(&j.id));
            for (id, error) in &failures {
                if let Some(job) = state.jobs.iter_mut().find(|j| j.id == *id) {
                    job.error = format!("Cleanup incomplete: {error}");
                }
            }
        }
        self.save()?;
        match failures.into_iter().next() {
            Some((_, error)) => Err(error),
            None => Ok(()),
        }
    }
    /// Valide les résultats, recrée les dossiers source, restaure les fichiers
    /// puis nettoie les dossiers cible vides. Une sélection partielle garde ses voisins ;
    /// chaque étape est sauvegardée pour permettre une nouvelle tentative après erreur.
    pub(super) fn rollback(&self, mut job: Job) {
        let _maintenance = self.shared.maintenance.lock().unwrap();
        self.update(job.id, |j| {
            j.state = TransferState::Undoing;
            j.error.clear();
        });
        let selected = |index: usize| {
            job.undo_entries
                .as_ref()
                .is_none_or(|indices| indices.contains(&index))
        };
        let indices = (0..job.entries.len())
            .filter(|i| selected(*i))
            .collect::<std::collections::HashSet<_>>();
        let retry = job.retry_entries.is_some();
        // Une restauration isolée de fichier peut nécessiter de recréer ses parents source supprimés.
        let ancestors = job
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                e.kind == "directory"
                    && (indices.iter().any(|i| {
                        job.entries[*i].source.starts_with(&e.source)
                            && job.entries[*i].destination.starts_with(&e.destination)
                    }) || job.retry_entries.as_ref().is_some_and(|indices| {
                        indices.iter().any(|i| {
                            job.entries[*i].source.starts_with(&e.source)
                                && job.entries[*i].destination.starts_with(&e.destination)
                        })
                    }))
            })
            .map(|(i, _)| i)
            .collect::<std::collections::HashSet<_>>();
        let partial = job.undo_entries.is_some();
        let result = (|| {
            self.save()?;
            // Indexer les sauvegardes par destination évite de parcourir tout le lot pour chaque fichier.
            let mut replacements: std::collections::HashMap<&Path, Vec<(usize, &PathBuf)>> =
                std::collections::HashMap::new();
            for (index, entry) in job.entries.iter().enumerate() {
                if indices.contains(&index) {
                    if let Some(record) = entry.undo.as_ref().filter(|record| !record.reverted) {
                        if let Some(backup) = &record.backup {
                            replacements
                                .entry(&entry.destination)
                                .or_default()
                                .push((index, backup));
                        }
                    }
                }
            }
            // Validate every output before altering any file. Later jobs are rolled back first.
            for (index, entry) in job.entries.iter().enumerate() {
                if indices.contains(&index) || ancestors.contains(&index) {
                    // Un fichier du même lot peut avoir été remplacé par une entrée suivante.
                    // Son résultat se trouve alors dans la sauvegarde de cette entrée, qui doit
                    // faire partie de la restauration. Le contrôle de contenu reste obligatoire.
                    let protected_output = replacements
                        .get(entry.destination.as_path())
                        .into_iter()
                        .flatten()
                        .filter(|(later, _)| *later > index)
                        .map(|(_, backup)| *backup)
                        .find(|backup| {
                            entry
                                .undo
                                .as_ref()
                                .and_then(|record| record.result.as_ref())
                                .is_some_and(|stamp| stamp.matches(backup))
                        });
                    if let Some(output) = protected_output {
                        let mut protected_entry = entry.clone();
                        protected_entry.destination = output.clone();
                        undo::preflight(&protected_entry)?;
                    } else {
                        undo::preflight(entry)?;
                    }
                }
            }
            self.restore_trees(&mut job, &indices)?;
            for (index, entry) in job.entries.iter_mut().enumerate() {
                if entry.kind == "directory"
                    && (indices.contains(&index) || ancestors.contains(&index))
                {
                    undo::restore_directory(entry, &mut |e| {
                        self.store_entry(job.id, index, e.clone())
                    })?;
                }
            }
            // Les fichiers sont restaurés en sens inverse pour défaire les effets dans l’ordre opposé.
            for (index, entry) in job.entries.iter_mut().enumerate().rev() {
                if entry.kind != "directory"
                    && indices.contains(&index)
                    && entry.state != TransferState::Undone
                {
                    entry.state = TransferState::Undoing;
                    self.store_entry(job.id, index, entry.clone())?;
                    undo::restore_file(entry, &mut |e| self.store_entry(job.id, index, e.clone()))?;
                }
            }
            for (index, entry) in job.entries.iter_mut().enumerate().rev() {
                if entry.kind == "directory" && indices.contains(&index) {
                    undo::finish_directory(entry, &mut |e| {
                        self.store_entry(job.id, index, e.clone())
                    })?;
                }
            }
            for (index, entry) in job.entries.iter().enumerate().rev() {
                if ancestors.contains(&index) && !indices.contains(&index) {
                    undo::restore_parent_metadata(entry)?;
                }
            }
            Ok::<(), String>(())
        })();
        let result = result.and_then(|()| {
            if retry {
                self.prepare_retry(&mut job)?;
            }
            Ok(())
        });
        if retry && result.is_ok() {
            return;
        }
        self.update(job.id, |j| {
            j.undo_requested = false;
            // La restauration d’une ligne a pu interrompre un lot : ses autres fichiers restent à faire.
            // Une ligne mise de côté par un débranchement n’a plus de veilleur : elle repart avec la
            // file, qui la mettra de nouveau de côté si le volume manque encore.
            let mut unfinished = false;
            if partial && !retry {
                for (index, entry) in j.entries.iter_mut().enumerate() {
                    if indices.contains(&index) || entry.hidden || entry.cancel {
                        continue;
                    }
                    if entry.state == TransferState::DeviceWaiting {
                        entry.state = TransferState::Waiting;
                        entry.error.clear();
                    }
                    unfinished |= entry.state == TransferState::Waiting
                        || (entry.kind != "directory"
                            && !terminal(&entry.state)
                            && entry.state != TransferState::Skipped);
                }
            }
            if let Err(error) = result {
                // L’échec reste sur les lignes choisies ; leurs voisines ne l’attendent pas.
                j.state = if unfinished {
                    j.undo_entries = None;
                    TransferState::Waiting
                } else {
                    TransferState::UndoError
                };
                j.error = format!("Restoration interrupted: {error}");
                for entry in &mut j.entries {
                    if entry.state == TransferState::Undoing {
                        entry.state = TransferState::Error;
                        entry.error = error.clone();
                    }
                }
                for index in &indices {
                    j.entries[*index].error = error.clone();
                    if j.entries[*index].state != TransferState::Undone {
                        j.entries[*index].state = TransferState::Error;
                    }
                }
            } else {
                j.undo_entries = None;
                if partial && !unfinished {
                    directories::finish(j);
                }
                j.state = if unfinished {
                    TransferState::Waiting
                } else if partial
                    && j.entries.iter().any(|e| {
                        e.state != TransferState::Undone && e.state != TransferState::Skipped
                    })
                {
                    if j.entries.iter().any(|e| {
                        e.state == TransferState::Cancelled || e.state == TransferState::Error
                    }) {
                        TransferState::Cancelled
                    } else {
                        TransferState::Done
                    }
                } else {
                    TransferState::Undone
                };
                j.error.clear();
                j.recovery = false;
            }
        });
        if let Err(error) = self.save() {
            self.update(job.id, |j| j.error = error);
        }
    }
}
