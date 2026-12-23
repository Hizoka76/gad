//! Estimation conservatrice de la place nécessaire, par système de fichiers.
//! Les destinations remplacées et sauvegardes occupent déjà le volume : ne jamais
//! déduire leur taille de la demande ni les compter deux fois comme allocation future.
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;

unsafe extern "C" {
    /// Pointeurs valides pendant l’appel ; renvoie zéro ou un code errno POSIX.
    fn sc_available_space(
        path: *const std::ffi::c_char,
        available: *mut u64,
        block: *mut u64,
    ) -> i32;
}

/// En dessous, l’écart entre taille et blocs vient surtout de l’arrondi ou de la compression.
const SPARSE_THRESHOLD: u64 = 1024 * 1024;
/// Octets réellement écrits par la copie d’un fichier creux : ses trous restent des trous.
/// Suivre les zones de données, et non les blocs alloués, reste juste sur un volume compressé.
fn written(source: &Path, size: u64, remote: bool) -> u64 {
    unsafe extern "C" {
        fn lseek(fd: i32, offset: i64, whence: i32) -> i64;
    }
    const SEEK_DATA: i32 = 3;
    const SEEK_HOLE: i32 = 4;
    // La copie avance par blocs de cette taille : une zone plus petite en écrit un entier.
    let step = copy_buffer(size).len() as u64;
    let sparse = !remote
        && size >= SPARSE_THRESHOLD
        && fs::symlink_metadata(source)
            .is_ok_and(|meta| meta.is_file() && meta.blocks().saturating_mul(512) < meta.len());
    if !sparse {
        return size;
    }
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(0x20000 | 0x800)
        .open(source)
    else {
        return size;
    };
    let (mut total, mut end) = (0u64, 0u64);
    // Un fichier très morcelé garde l’estimation prudente plutôt qu’un parcours sans fin.
    for _ in 0..100_000 {
        // SAFETY : descripteur ouvert pendant tout l’appel, sans pointeur transmis.
        let data = unsafe { lseek(file.as_raw_fd(), end as i64, SEEK_DATA) };
        if data < 0 {
            // ENXIO : plus aucune donnée après cette position.
            return if std::io::Error::last_os_error().raw_os_error() == Some(6) {
                total.min(size)
            } else {
                size
            };
        }
        // SAFETY : même descripteur.
        let hole = unsafe { lseek(file.as_raw_fd(), data, SEEK_HOLE) };
        if hole <= data {
            return size;
        }
        let start = (data as u64 / step * step).max(end);
        let stop = (hole as u64).div_ceil(step) * step;
        total = total.saturating_add(stop.saturating_sub(start));
        end = stop.max(end);
        if end >= size {
            return total.min(size);
        }
    }
    size
}

/// Demande indépendante de l’état partagé, pour effectuer les lectures hors du verrou moteur.
struct Demand {
    job: u64,
    path: PathBuf,
    size: u64,
    resident: u64,
    resident_device: Option<u64>,
    remote: bool,
}
#[derive(Clone)]
pub(super) struct Volume {
    pub(super) device: u64,
    pub(super) available: u64,
    pub(super) block: u64,
}
/// Utilise le parent de la cible : un lien final sera remplacé, pas suivi.
pub(super) fn volume(path: &Path) -> Result<Volume, String> {
    let mut parent = path.parent().ok_or("Destination has no parent")?;
    loop {
        match fs::metadata(parent) {
            Ok(meta) if meta.is_dir() => {
                let directory = fs::File::open(parent).map_err(|e| e.to_string())?;
                if fast_move::descriptor_is_kio_fuse(&directory) {
                    return Err("Remote space cannot be checked through KIO Fuse".into());
                }
                let name =
                    CString::new(parent.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
                let (mut available, mut block) = (0, 0);
                // SAFETY : chaîne terminée par zéro et deux adresses exclusives de u64.
                let error =
                    unsafe { sc_available_space(name.as_ptr(), &mut available, &mut block) };
                if error != 0 {
                    return Err(std::io::Error::from_raw_os_error(error).to_string());
                }
                return Ok(Volume {
                    device: meta.dev(),
                    available,
                    block,
                });
            }
            Ok(_) => return Err("A parent of the destination is not a folder".into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                parent = parent
                    .parent()
                    .ok_or("No accessible parent of the destination")?;
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}
/// Arrondit chaque fichier aux blocs du volume ; u128 évite tout débordement de la somme.
fn needed(demand: &Demand, block: u64, device: u64) -> u128 {
    let block = u128::from(block.max(1));
    let total = u128::from(demand.size).div_ceil(block) * block;
    total.saturating_sub(if demand.resident_device == Some(device) {
        u128::from(demand.resident)
    } else {
        0
    })
}
/// Ne compare que les volumes du lot lancé, en réservant aussi leurs autres lots analysés.
fn assess(
    demands: &[Demand],
    id: u64,
    probe: impl Fn(&Path) -> Result<Volume, String>,
) -> Result<String, String> {
    let mut volumes: BTreeMap<u64, (Volume, PathBuf, u128)> = BTreeMap::new();
    let mut paths: BTreeMap<PathBuf, Result<Volume, String>> = BTreeMap::new();
    let mut warnings = BTreeSet::new();
    // Une seule interrogation par dossier, y compris en cas de capacité indisponible.
    let mut cached = |path: &Path| {
        let key = path.parent().unwrap_or(path).to_path_buf();
        paths.entry(key).or_insert_with(|| probe(path)).clone()
    };
    for demand in demands.iter().filter(|d| d.job == id) {
        if demand.remote {
            warnings.insert("Available space cannot be checked on the remote KIO Fuse destination; transfer continues without an estimate.".to_string());
            continue;
        }
        match cached(&demand.path) {
            Ok(v) => {
                volumes
                    .entry(v.device)
                    .or_insert((v, demand.path.clone(), 0));
            }
            Err(error) => {
                warnings.insert(format!("Free space could not be checked for {}: {error}. The transfer continues without a complete estimate.",demand.path.display()));
            }
        }
    }
    let devices: BTreeSet<_> = volumes.keys().copied().collect();
    if !devices.is_empty() {
        for demand in demands {
            if demand.remote {
                continue;
            }
            let v = match cached(&demand.path) {
                Ok(v) => v,
                Err(error) => {
                    warnings.insert(format!(
                        "Incomplete queue estimate for {}: {error}",
                        demand.path.display()
                    ));
                    continue;
                }
            };
            if !devices.contains(&v.device) {
                continue;
            }
            let (budget, _, required) = volumes.get_mut(&v.device).unwrap();
            budget.available = budget.available.min(v.available);
            *required = required.saturating_add(needed(demand, v.block, v.device));
        }
    }
    for (_, (v, path, required)) in volumes {
        if required > u128::from(v.available) {
            return Err(format!("Not enough space on {}: the queue needs {} bytes, {} bytes are available. Replaced files are kept for restoration. Free some space, then retry the batch.",path.display(),required,v.available));
        }
    }
    let mut shown = warnings.iter().take(3).cloned().collect::<Vec<_>>();
    if warnings.len() > 3 {
        shown.push(format!(
            "{} other destinations could not be checked",
            warnings.len() - 3
        ));
    }
    Ok(shown.join(" · "))
}
/// Capture minimale sans E/S : seules les données utiles quittent le verrou moteur.
struct PendingDemand {
    demand: Demand,
    source: PathBuf,
    staging: Option<(PathBuf, undo::Stamp)>,
}
impl PendingDemand {
    fn capture(id: u64, remote: bool, entry: &Entry) -> Self {
        Self {
            demand: Demand {
                job: id,
                path: entry.destination.clone(),
                size: entry.size,
                resident: 0,
                resident_device: None,
                remote,
            },
            source: entry.source.clone(),
            staging: entry
                .undo
                .as_ref()
                .and_then(|record| Some((record.staging.clone()?, record.staging_stamp.clone()?))),
        }
    }
    /// Les blocs sont lus après déverrouillage et seulement si le temporaire possède encore la bonne identité.
    fn resolve(mut self) -> Demand {
        self.demand.size = written(&self.source, self.demand.size, self.demand.remote);
        if let Some((path, stamp)) = &self.staging {
            if let Some((resident, device)) = owned_blocks(path, stamp) {
                self.demand.resident = resident;
                self.demand.resident_device = Some(device);
            }
        }
        self.demand
    }
}
/// Le même contrôle d’identité sert aux captures différées et aux simulations déjà hors verrou.
fn owned_blocks(path: &Path, stamp: &undo::Stamp) -> Option<(u64, u64)> {
    let meta = fs::symlink_metadata(path).ok()?;
    (meta.is_file() && stamp.owns_metadata(&meta))
        .then(|| (meta.blocks().saturating_mul(512), meta.dev()))
}
/// La simulation emprunte son reçu existant sans en recopier les chemins ni les empreintes.
fn demand(id: u64, remote: bool, entry: &Entry) -> Demand {
    let allocation = entry.undo.as_ref().and_then(|record| {
        owned_blocks(record.staging.as_deref()?, record.staging_stamp.as_ref()?)
    });
    Demand {
        job: id,
        path: entry.destination.clone(),
        size: written(&entry.source, entry.size, remote),
        resident: allocation.map_or(0, |value| value.0),
        resident_device: allocation.map(|value| value.1),
        remote,
    }
}

impl Engine {
    /// Compte ce lot, ceux qui passent avant lui et celui qui écrit déjà ; les suivants attendent leur tour.
    /// Capture la file sous verrou, puis consulte les volumes et temporaires sans verrou.
    pub(super) fn check_queue_space(&self, id: u64) -> Result<(), String> {
        let pending = {
            let mut state = self.shared.state.lock().unwrap();
            let view = row_queue::layout(&mut state);
            let jobs = state
                .jobs
                .iter()
                .map(|job| (job.id, &**job))
                .collect::<std::collections::HashMap<_, _>>();
            let mut ahead = true;
            let mut pending = Vec::new();
            for key in &view.ordered {
                let Some(job) = jobs.get(&key.job) else {
                    continue;
                };
                let Some(entry) = key.index.map(|index| &job.entries[index]) else {
                    continue;
                };
                // Une ligne en pause ou en conflit n’écrira qu’après un nouveau contrôle de son lot.
                let writing = match entry.state {
                    TransferState::Waiting => state.row_ready(job, entry),
                    TransferState::Running | TransferState::Verifying => true,
                    _ => false,
                };
                if entry.kind != "file" || !writing || entry.cancel || entry.hidden {
                    continue;
                }
                let own = job.id == id;
                ahead &= !own;
                // Un lot placé plus loin dans la file ne retient pas celui-ci : il sera contrôlé à son tour.
                if (own || ahead || state.active.contains_key(&job.id))
                    && !job.start_required
                    && !terminal(&job.state)
                    && !job.cancel
                    && !job.undo_requested
                    && !job.fast_move
                {
                    pending.push(PendingDemand::capture(
                        job.id,
                        job.destination_url.is_some(),
                        entry,
                    ));
                }
            }
            pending
        };
        let demands = pending
            .into_iter()
            .map(PendingDemand::resolve)
            .collect::<Vec<_>>();
        let warning = assess(&demands, id, volume)?;
        self.update(id, |job| job.space_warning = warning);
        Ok(())
    }
    /// Dernier contrôle du fichier effectivement alloué, après résolution d’un éventuel conflit.
    pub(super) fn check_file_space(
        &self,
        id: u64,
        index: usize,
        effective: &Entry,
    ) -> Result<(), String> {
        if effective.kind != "file" {
            return Ok(());
        }
        let mut pending = {
            let state = self.shared.state.lock().unwrap();
            let job = state
                .jobs
                .iter()
                .find(|j| j.id == id)
                .ok_or("Batch not found")?;
            if !job.verify_space {
                return Ok(());
            }
            PendingDemand::capture(id, job.destination_url.is_some(), &job.entries[index])
        };
        pending.demand.path = effective.destination.clone();
        pending.demand.size = effective.size;
        let warning = assess(&[pending.resolve()], id, volume)?;
        if !warning.is_empty() {
            self.update(id, |job| job.space_warning = warning);
        }
        Ok(())
    }
}

impl Engine {
    /// Réutilise les mêmes blocs et réservations que le contrôle avant copie.
    /// Les sauvegardes présentes sont informatives : disponibles les déduit déjà.
    pub(super) fn simulation_space(
        &self,
        rows: &[Value],
        jobs: &[Job],
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<(Vec<Value>, bool), String> {
        let mut totals: BTreeMap<String, Value> = BTreeMap::new();
        let mut complete = true;
        let checkpoint = || {
            if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                Err("Simulation canceled".to_string())
            } else {
                Ok(())
            }
        };
        let mut probes: BTreeMap<PathBuf, Result<Volume, String>> = BTreeMap::new();
        let mut probe = |path: &Path| {
            probes
                .entry(path.parent().unwrap_or(path).into())
                .or_insert_with(|| volume(path))
                .clone()
        };
        for row in rows {
            checkpoint()?;
            if matches!(row["action"].as_str(), Some("excluded" | "error")) {
                continue;
            }
            let path = Path::new(
                row["destination"]
                    .as_str()
                    .ok_or("Invalid simulation destination")?,
            );
            let capacity = probe(path);
            let size = written(
                Path::new(row["source"].as_str().unwrap_or("")),
                row["size"].as_u64().unwrap_or(0),
                capacity.is_err(),
            );
            let (key, available, block, warning) = match &capacity {
                Ok(v) => (
                    v.device.to_string(),
                    Some(v.available),
                    v.block,
                    String::new(),
                ),
                Err(e) => {
                    complete = false;
                    (
                        format!("unknown:{}", path.parent().unwrap_or(path).display()),
                        None,
                        1,
                        e.clone(),
                    )
                }
            };
            let required = if row["fast_move"] == true {
                0
            } else {
                // Un fichier vide n’occupe aucun bloc de données, comme au contrôle avant copie.
                u128::from(size).div_ceil(u128::from(block.max(1))) * u128::from(block.max(1))
            };
            let total=totals.entry(key).or_insert_with(||json!({"path":path.parent(),"available":available,"required":0,"queued":0,"retained":0,"warning":warning}));
            total["required"] = json!(total["required"]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(u64::try_from(required).unwrap_or(u64::MAX)));
        }
        let mut backups = std::collections::HashSet::new();
        for job in jobs {
            for entry in &job.entries {
                checkpoint()?;
                // Un dossier sauvegardé peut contenir tout un arbre ; compter ses blocs
                // sans suivre les liens et sans compter deux fois un lien physique.
                let mut pending = entry
                    .undo
                    .as_ref()
                    .and_then(|r| r.backup.clone())
                    .into_iter()
                    .collect::<Vec<_>>();
                while let Some(path) = pending.pop() {
                    checkpoint()?;
                    let meta = match fs::symlink_metadata(&path) {
                        Ok(m) => m,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(_) => {
                            complete = false;
                            continue;
                        }
                    };
                    if !backups.insert((meta.dev(), meta.ino())) {
                        continue;
                    }
                    if let Some(total) = totals.get_mut(&meta.dev().to_string()) {
                        total["retained"] = json!(total["retained"]
                            .as_u64()
                            .unwrap_or(0)
                            .saturating_add(meta.blocks().saturating_mul(512)));
                    }
                    if meta.is_dir() {
                        match fs::read_dir(&path) {
                            Ok(children) => {
                                for child in children {
                                    match child {
                                        Ok(child) => pending.push(child.path()),
                                        Err(_) => complete = false,
                                    }
                                }
                            }
                            Err(_) => complete = false,
                        }
                    }
                }
                if terminal(&job.state)
                    || job.cancel
                    || job.undo_requested
                    || job.fast_move
                    || entry.kind != "file"
                    || terminal(&entry.state)
                    || entry.state == TransferState::Skipped
                    || entry.cancel
                    || entry.hidden
                {
                    continue;
                }
                let demand = demand(job.id, job.destination_url.is_some(), entry);
                match probe(&entry.destination) {
                    Ok(v) => {
                        if let Some(total) = totals.get_mut(&v.device.to_string()) {
                            let bytes = u64::try_from(needed(&demand, v.block, v.device))
                                .unwrap_or(u64::MAX);
                            total["queued"] =
                                json!(total["queued"].as_u64().unwrap_or(0).saturating_add(bytes));
                        }
                    }
                    Err(_) => complete = false,
                }
            }
        }
        Ok((totals.into_values().collect(), complete))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn item(job: u64, path: &str, size: u64) -> Demand {
        Demand {
            job,
            path: path.into(),
            size,
            resident: 0,
            resident_device: None,
            remote: false,
        }
    }
    fn probe(path: &Path) -> Result<Volume, String> {
        Ok(Volume {
            device: if path.starts_with("/other") { 2 } else { 1 },
            available: 100,
            block: 1,
        })
    }
    #[test]
    /// Le sondage différé lit les blocs actuels mais ne crédite jamais un temporaire remplacé.
    fn minimal_demand_probes_fresh_owned_staging_after_capture() {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = std::env::temp_dir().join(format!(
            "gad-space-capture-{}-{}",
            std::process::id(),
            snapshot::touch()
        ));
        fs::create_dir(&root).unwrap();
        let _cleanup = Cleanup(root.clone());
        let staging = root.join("staging");
        fs::write(&staging, []).unwrap();
        let mut entry: Entry = serde_json::from_value(json!({"source":"/unused-source","destination":"/destination/f","kind":"file","size":65536,"copied":0,"verified":0,"state":"waiting","error":""})).unwrap();
        entry.undo = Some(undo::Record {
            staging: Some(staging.clone()),
            staging_stamp: Some(undo::Stamp::read(&staging).unwrap()),
            ..Default::default()
        });
        let pending = PendingDemand::capture(7, false, &entry);
        fs::write(&staging, vec![7; 65536]).unwrap();
        let metadata = fs::symlink_metadata(&staging).unwrap();
        let current = pending.resolve();
        assert_eq!(current.resident, metadata.blocks().saturating_mul(512));
        assert_eq!(current.resident_device, Some(metadata.dev()));
        assert_eq!(current.path, entry.destination);
        assert_eq!(current.size, 65536);
        let pending = PendingDemand::capture(7, false, &entry);
        fs::rename(&staging, root.join("original")).unwrap();
        fs::write(&staging, b"external").unwrap();
        let replaced = pending.resolve();
        assert_eq!(replaced.resident, 0);
        assert_eq!(replaced.resident_device, None);
    }
    #[test]
    fn waiting_and_paused_batches_share_capacity_without_subtracting_old_targets() {
        assert!(
            assess(&[item(1, "/disk/a", 60), item(2, "/disk/b", 50)], 1, probe)
                .unwrap_err()
                .contains("110 bytes")
        );
        assert!(assess(&[item(1, "/disk/a", 60), item(2, "/disk/b", 40)], 1, probe).is_ok());
    }
    #[test]
    fn independent_volumes_do_not_consume_each_others_budget() {
        assert!(assess(&[item(1, "/disk/a", 60), item(2, "/other/b", 90)], 1, probe).is_ok());
        assert!(assess(
            &[item(1, "/disk/a", 60), item(1, "/other/b", 101)],
            1,
            probe
        )
        .is_err());
    }
    #[test]
    fn allocated_partial_blocks_are_not_reserved_twice() {
        let mut d = item(1, "/disk/a", 140);
        d.resident = 40;
        d.resident_device = Some(1);
        assert!(assess(&[d], 1, probe).is_ok());
    }
    #[test]
    fn partial_allocated_on_another_volume_is_not_a_discount() {
        let mut d = item(1, "/disk/a", 140);
        d.resident = 40;
        d.resident_device = Some(2);
        assert!(assess(&[d], 1, probe).is_err());
    }
    #[test]
    fn each_file_is_rounded_and_sums_cannot_wrap() {
        assert_eq!(needed(&item(1, "/disk/a", 1), 4096, 1), 4096);
        let huge = [item(1, "/disk/a", u64::MAX), item(2, "/disk/b", u64::MAX)];
        assert!(assess(&huge, 1, probe).is_err());
    }
    #[test]
    fn known_shortage_still_blocks_when_another_volume_is_unknown() {
        let items = [item(1, "/disk/a", 101), item(1, "/unknown/b", 1)];
        assert!(assess(&items, 1, |p| if p.starts_with("/unknown") {
            Err("indisponible".into())
        } else {
            probe(p)
        })
        .unwrap_err()
        .contains("Not enough space"));
    }
    #[test]
    fn unknown_and_remote_capacity_warn_without_blocking() {
        assert!(
            !assess(&[item(1, "/disk/a", 1)], 1, |_| Err("indisponible".into()))
                .unwrap()
                .is_empty()
        );
        let mut remote = item(1, "/disk/a", 1);
        remote.remote = true;
        assert!(assess(&[remote], 1, probe).unwrap().contains("remote"));
    }
}
