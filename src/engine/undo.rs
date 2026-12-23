//! Primitives de restauration et contrôle d’appartenance des fichiers.
//! Un chemin seul ne suffit pas : les empreintes d’identité et, pour les résultats
//! ordinaires, le contenu permettent de refuser la suppression d’un fichier modifié.

use super::*;
use serde::{Deserialize, Serialize};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::time::{Duration, SystemTime};

fn system_time(seconds: i64, nanos: i64) -> Option<SystemTime> {
    if seconds >= 0 {
        SystemTime::UNIX_EPOCH.checked_add(Duration::new(seconds as u64, nanos as u32))
    } else {
        SystemTime::UNIX_EPOCH
            .checked_sub(Duration::from_secs(seconds.unsigned_abs()))
            .and_then(|t| t.checked_add(Duration::from_nanos(nanos as u64)))
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
/// Empreinte d’un chemin : identité de fichier et métadonnées utiles aux contrôles de restauration.
pub(super) struct Stamp {
    /// Identifiant du périphérique hébergeant l’élément.
    dev: u64,
    /// Inode, à interpréter avec dev pour identifier le fichier.
    ino: u64,
    /// Taille observée ; elle peut évoluer légitimement pour un dossier.
    len: u64,
    /// Partie entière de la date de modification Unix.
    seconds: i64,
    /// Précision nanoseconde de la date de modification.
    nanos: i64,
    /// Permissions Unix et bits de type observés.
    mode: u32,
    /// Propriétaire et groupe ; absents des anciens journaux, qui restent lisibles.
    #[serde(default)]
    owner: Option<(u32, u32)>,
    /// Type attendu : fichier, dossier ou lien symbolique.
    kind: String,
    /// Texte de la cible si l’élément est un lien symbolique.
    #[serde(skip_serializing_if = "Option::is_none")]
    link: Option<PathBuf>,
}
impl Stamp {
    /// Ne change que le numéro de périphérique après preuve d’un UUID de volume identique.
    pub(super) fn rebind(&mut self, devices: &std::collections::HashMap<u64, u64>) {
        if let Some(device) = devices.get(&self.dev) {
            self.dev = *device;
        }
    }
    /// Capture l’identité et les métadonnées du chemin sans suivre un lien symbolique.
    pub(super) fn read(path: &Path) -> Result<Self, String> {
        let m = fs::symlink_metadata(path)
            .map_err(|e| format!("{} : {}", path.display(), reconnect::io_error(e)))?;
        Self::from_metadata(path, &m)
    }
    /// Réutilise une capture faite dans la même étape, sans retirer les revalidations suivantes.
    pub(super) fn from_metadata(path: &Path, m: &fs::Metadata) -> Result<Self, String> {
        Ok(Self {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            seconds: m.mtime(),
            nanos: m.mtime_nsec(),
            mode: m.mode(),
            owner: Some((m.uid(), m.gid())),
            kind: if m.is_dir() {
                "directory"
            } else if m.file_type().is_symlink() {
                "link"
            } else {
                "file"
            }
            .into(),
            link: if m.file_type().is_symlink() {
                Some(fs::read_link(path).map_err(reconnect::io_error)?)
            } else {
                None
            },
        })
    }
    /// Identité seule des temporaires, dont les taille et dates changent pendant la copie.
    pub(super) fn owns_metadata(&self, meta: &fs::Metadata) -> bool {
        meta.dev() == self.dev
            && meta.ino() == self.ino
            && source_kind(meta) == Some(self.kind.as_str())
    }
    pub(super) fn same_inode(&self, path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|meta| self.owns_metadata(&meta))
    }
    /// Vérifie qu’un chemin correspond à l’empreinte. Pour un dossier, seuls
    /// l’identité et le type sont stables lorsque son contenu change.
    pub(super) fn matches(&self, path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|meta| self.matches_metadata(path, &meta))
    }
    /// Une capture fraîche suffit pour comparer identité, propriétés et texte du lien.
    pub(super) fn matches_metadata(&self, path: &Path, meta: &fs::Metadata) -> bool {
        Self::from_metadata(path, meta).is_ok_and(|m| {
            self.dev == m.dev
                && self.ino == m.ino
                && self.kind == m.kind
                && (self.kind == "directory"
                    || (self.len == m.len
                        && self.mode == m.mode
                        && self.owner.is_none_or(|owner| m.owner == Some(owner))
                        && self.seconds == m.seconds
                        && self.nanos == m.nanos
                        && self.link == m.link))
        })
    }
    /// Un renommage conserve aussi les métadonnées des dossiers ; ctime est contrôlé séparément quand il doit rester stable.
    pub(super) fn matches_fast_metadata(&self, path: &Path, meta: &fs::Metadata) -> bool {
        Self::from_metadata(path, meta).is_ok_and(|now| {
            self.dev == now.dev
                && self.ino == now.ino
                && self.kind == now.kind
                && self.len == now.len
                && self.mode == now.mode
                && self.owner == now.owner
                && self.seconds == now.seconds
                && self.nanos == now.nanos
                && self.link == now.link
        })
    }
    /// Vérifie le périphérique d’un parent existant pour ne pas restaurer dans
    /// le point de montage vide d’un volume qui aurait disparu.
    pub(super) fn volume(&self, path: &Path) -> Result<(), String> {
        let mut parent = path.parent();
        while let Some(p) = parent {
            match fs::symlink_metadata(p) {
                Ok(meta) => {
                    if !meta.is_dir() || meta.file_type().is_symlink() {
                        return Err(format!("Folder moved or replaced, kept: {}", p.display()));
                    }
                    return if meta.dev() == self.dev {
                        Ok(())
                    } else {
                        Err(format!("The original volume is not available at {}. Mount it again before restoring",p.display()))
                    };
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => parent = p.parent(),
                Err(error) => return Err(error.to_string()),
            }
        }
        Err("Transfer volume not found".into())
    }
    /// Une source vidée par son déplacement garde la date qu’elle avait avant.
    pub(super) fn with_date(mut self, date: Option<(i64, i64)>) -> Self {
        if let Some((seconds, nanos)) = date {
            (self.seconds, self.nanos) = (seconds, nanos);
        }
        self
    }
    /// Date un dossier créé par Gad, s’il est encore à sa place. L’échec ne concerne que cette date.
    pub(super) fn date_directory(&self, path: &Path, (seconds, nanos): (i64, i64)) {
        let Some(time) = system_time(seconds, nanos) else {
            return;
        };
        // O_DIRECTORY | O_NOFOLLOW : ne jamais dater un remplaçant ni la cible d’un lien.
        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(0x10000 | 0x20000)
            .open(path);
        if let Ok(folder) = opened {
            if folder
                .metadata()
                .is_ok_and(|meta| self.owns_metadata(&meta))
            {
                let _ = folder.set_times(fs::FileTimes::new().set_modified(time));
            }
        }
    }
    /// Rétablit les permissions et la date prises en charge, hors liens symboliques.
    fn metadata(&self, path: &Path, owner: &Stamp) -> Result<(), String> {
        self.metadata_with(path, owner, || {})
    }
    /// Le rappel permet de tester une substitution exactement après l’ouverture du chemin.
    fn metadata_with(
        &self,
        path: &Path,
        owner: &Stamp,
        after_pin: impl FnOnce(),
    ) -> Result<(), String> {
        if self.kind == "link" {
            return Ok(());
        }
        // O_PATH permet d’identifier le montage même si les permissions à restaurer interdisent la lecture.
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(0x200000 | 0x20000)
            .open(path)
            .map_err(|error| error.to_string())?;
        let changed = || "Restored source changed; destination kept".to_owned();
        if self.kind != owner.kind
            || !owner.owns_metadata(&file.metadata().map_err(|e| e.to_string())?)
        {
            return Err(changed());
        }
        after_pin();
        if fast_move::descriptor_is_kio_fuse(&file) {
            return if owner.same_inode(path) {
                Ok(())
            } else {
                Err(changed())
            };
        }
        let time = system_time(self.seconds, self.nanos);
        // Une répétition après le dernier chmod peut retrouver un fichier devenu illisible.
        // Si toutes les propriétés sont déjà appliquées, aucun accès en lecture n’est nécessaire.
        let current = file.metadata().map_err(|e| e.to_string())?;
        if current.mode() & 0o7777 == self.mode & 0o7777
            && time.is_none_or(|t| current.modified().ok() == Some(t))
        {
            return if owner.same_inode(path) {
                Ok(())
            } else {
                Err(changed())
            };
        }
        // Ne jamais suivre un lien ni attendre sur un FIFO substitué. Les deux écritures
        // portent ensuite sur ce même descripteur, même si son nom est déplacé entre-temps.
        let output = OpenOptions::new()
            .read(true)
            .custom_flags(0x20000 | 0x800)
            .open(path)
            .map_err(|e| e.to_string())?;
        if !owner.owns_metadata(&output.metadata().map_err(|e| e.to_string())?) {
            return Err(changed());
        }
        if let Some(t) = time {
            output
                .set_times(fs::FileTimes::new().set_modified(t))
                .map_err(|e| e.to_string())?;
        }
        output
            .set_permissions(fs::Permissions::from_mode(self.mode & 0o7777))
            .map_err(|e| e.to_string())?;
        if !owner.same_inode(path) {
            return Err(changed());
        }
        Ok(())
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
/// Journal d’une entrée. Les champs optionnels décrivent les étapes déjà prévues ou réalisées ;
/// ils permettent de reprendre une restauration sans supposer qu’une étape a été terminée.
pub(super) struct Record {
    /// Préfixe durable d’une copie non encore publiée ; absent après la phase de publication.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume: Option<resume::Point>,
    /// Racine déplacée d’un seul renommage ; ses descendants possèdent aussi leur propre journal.
    pub directory_move: bool,
    /// Le résultat est l’original renommé : son retour conserve l’inode et ne détruit aucun contenu.
    pub rename_move: bool,
    /// Ctime après renommage : détecte une modification même si la taille et mtime ont été rétablies.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rename_ctime: Option<(i64, i64)>,
    /// Chemin privé utilisé avant la publication de la copie.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staging: Option<PathBuf>,
    /// Identité du temporaire pour ne pas supprimer un remplacement externe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staging_stamp: Option<Stamp>,
    /// Empreinte du résultat prévu lors de la publication.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Stamp>,
    /// MD5 du contenu copié, utilisé pour protéger une suppression de restauration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// Ancienne destination déplacée à l’abri avant son remplacement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup: Option<PathBuf>,
    /// Empreinte de cette ancienne destination sauvegardée.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original: Option<Stamp>,
    /// Ctime de la sauvegarde après son renommage : détecte aussi une mtime rétablie.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_ctime: Option<(i64, i64)>,
    /// Les services KIO sans ctime stable sont contrôlés par contenu avant restauration ou nettoyage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_digest: Option<String>,
    /// Version de la source avant sa suppression ou du dossier avant son retrait.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_stamp: Option<Stamp>,
    /// La suppression de la source d’un fichier a été journalisée.
    pub source_removed: bool,
    /// Le retrait du dossier source a été journalisé.
    pub source_dir_removed: bool,
    /// Empreinte de la source préparée ou publiée par une restauration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restored_source: Option<Stamp>,
    /// Date de la source d’un dossier créé par Gad, appliquée quand son contenu est en place.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder_date: Option<(i64, i64)>,
    /// Emplacement privé de la source en cours de restauration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_staging: Option<PathBuf>,
    /// Cette entrée a achevé sa restauration ; les étapes ne doivent pas être rejouées.
    pub reverted: bool,
}

impl Record {
    /// Ctime reste léger sur POSIX ; un fournisseur sans date fiable exige une empreinte de contenu.
    pub(super) fn remember_backup_version(
        &mut self,
        path: &Path,
        metadata: &fs::Metadata,
        reliable_ctime: bool,
        mut checkpoint: impl FnMut() -> Result<(), String>,
    ) -> Result<(), String> {
        self.backup_ctime = reliable_ctime.then_some((metadata.ctime(), metadata.ctime_nsec()));
        self.backup_digest = if !reliable_ctime && metadata.is_file() {
            Some(md5_file(path, None, |_| checkpoint())?)
        } else {
            None
        };
        Ok(())
    }
    /// Les empreintes de contenu, dates et inodes restent contrôlées après un changement de dev_t.
    pub(super) fn rebind(&mut self, devices: &std::collections::HashMap<u64, u64>) {
        for stamp in [
            &mut self.staging_stamp,
            &mut self.result,
            &mut self.original,
            &mut self.source_stamp,
            &mut self.restored_source,
        ]
        .into_iter()
        .flatten()
        {
            stamp.rebind(devices);
        }
        if let Some(point) = &mut self.resume {
            point.rebind(devices);
        }
    }
}
/// Teste l’existence du chemin lui-même, y compris celle d’un lien pendant.
fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}
/// Refuse une suppression ou un déplacement si l’empreinte ne correspond plus.
fn own(path: &Path, stamp: &Stamp) -> Result<(), String> {
    if stamp.matches(path) {
        Ok(())
    } else {
        Err(format!(
            "Item modified or replaced, kept: {}",
            path.display()
        ))
    }
}
/// Rend durable le changement de nom dans le répertoire parent.
fn sync_parent(path: &Path) -> Result<(), String> {
    sync_directory(path.parent().ok_or("Missing parent")?).map_err(|e| e.to_string())
}
/// Met à jour la copie locale du journal puis appelle la sauvegarde fournie.
fn persist(
    entry: &mut Entry,
    r: &Record,
    save: &mut impl FnMut(&Entry) -> Result<(), String>,
) -> Result<(), String> {
    entry.undo = Some(r.clone());
    save(entry)
}
/// Réserve un dossier privé avec un nom unique et des permissions 0700.
/// Le nom ne resservira pas : un dossier oublié par un arrêt brutal ne doit jamais être
/// confondu avec le temporaire, déjà publié, d’une autre ligne de l’historique.
pub(super) fn private_directory(parent: &Path, prefix: &str) -> Result<PathBuf, String> {
    static NEXT: std::sync::OnceLock<std::sync::atomic::AtomicU64> = std::sync::OnceLock::new();
    let next = NEXT.get_or_init(|| {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        std::sync::atomic::AtomicU64::new(now.map_or(0, |now| now.as_nanos() as u64))
    });
    for _ in 0..1000 {
        let n = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = parent.join(format!(".gad-{prefix}-{}-{n:x}", std::process::id()));
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.to_string()),
        }
    }
    Err("Unable to reserve temporary folder".into())
}
/// Détermine si la destination est encore le résultat publié par Gad.
/// Distingue aussi une destination jamais publiée d’un résultat modifié ou remplacé.
pub(super) fn check_output(entry: &Entry, r: &Record) -> Result<bool, String> {
    if !exists(&entry.destination) {
        if let Some(stamp) = r.result.as_ref().or(r.staging_stamp.as_ref()) {
            stamp.volume(&entry.destination)?;
        }
        return Ok(false);
    }
    if let Some(stamp) = &r.result {
        if stamp.matches(&entry.destination) {
            if r.rename_move && r.digest.is_none() && entry.kind == "file" {
                let meta = fs::symlink_metadata(&entry.destination).map_err(|e| e.to_string())?;
                if r.rename_ctime != Some((meta.ctime(), meta.ctime_nsec())) {
                    return Err(format!("Fast-move result modified, or rename interrupted before the journal was saved; kept: {}", entry.destination.display()));
                }
            }
            if let Some(digest) = &r.digest {
                if md5_file(&entry.destination, None, |_| Ok(()))? != *digest {
                    return Err(format!(
                        "Contents modified, kept: {}",
                        entry.destination.display()
                    ));
                }
            }
            return Ok(true);
        }
    }
    if r.original
        .as_ref()
        .is_some_and(|s| s.matches(&entry.destination))
        && r.backup.as_ref().is_none_or(|p| !exists(p))
    {
        return Ok(false);
    }
    // No publication was planned: a pre-existing directory belongs to the user.
    if r.result.is_none() && r.backup.is_none() {
        return Ok(false);
    }
    Err(format!(
        "Destination modified since the transfer, kept: {}",
        entry.destination.display()
    ))
}
/// Les mêmes garanties protègent la restauration et l’abandon de son historique.
fn check_backup_file(backup: &Path, record: &Record) -> Result<(), String> {
    own(
        backup,
        record
            .original
            .as_ref()
            .ok_or("Incomplete replacement journal")?,
    )?;
    if let Some(expected) = record.backup_ctime {
        let meta = fs::symlink_metadata(backup).map_err(|error| error.to_string())?;
        if expected != (meta.ctime(), meta.ctime_nsec()) {
            return Err("Backup changed since the transfer; files kept".into());
        }
    }
    if let Some(expected) = &record.backup_digest {
        if md5_file(backup, None, |_| Ok(()))? != *expected {
            return Err("Backup changed since the transfer; files kept".into());
        }
    }
    Ok(())
}
/// Contrôle la sauvegarde avant toute suppression du résultat et avant son retour.
fn check_backup(entry: &Entry, r: &Record) -> Result<(), String> {
    // L’ancienne destination doit encore correspondre au journal avant toute manipulation de sa sauvegarde.
    if let Some(backup) = &r.backup {
        if let Some(stamp) = &r.original {
            stamp.volume(backup)?;
        }
        if exists(backup) {
            check_backup_file(backup, r)?;
        } else if !r
            .original
            .as_ref()
            .is_some_and(|stamp| stamp.matches(&entry.destination))
        {
            return Err(format!(
                "Backup of the replaced file is missing; destination kept: {}",
                backup.display()
            ));
        }
    }
    Ok(())
}
/// Une source déjà remise en place peut avoir été éditée depuis une restauration interrompue.
fn check_restored_source(entry: &Entry, r: &Record) -> Result<(), String> {
    if r.source_removed && entry.kind == "file" && exists(&entry.source) {
        if let Some(digest) = &r.digest {
            if md5_file(&entry.source, None, |_| Ok(()))? != *digest {
                return Err("Restored source changed; destination kept".into());
            }
        }
    }
    Ok(())
}
/// Les parents source peuvent manquer avant restauration ; les parents existants
/// doivent rester des dossiers réels, sans redirection par lien symbolique.
fn check_parents(path: &Path) -> Result<(), String> {
    let mut parent = path.parent();
    while let Some(directory) = parent {
        match fs::symlink_metadata(directory) {
            Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
                return Err(format!(
                    "Folder moved or replaced, kept: {}",
                    directory.display()
                ));
            }
            Ok(_) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(reconnect::io_error(error)),
        }
        parent = directory.parent();
    }
    Ok(())
}
/// Réutilisé après une copie de retour : ses parents peuvent avoir été redirigés entre-temps.
fn check_paths(entry: &Entry, r: &Record) -> Result<(), String> {
    check_parents(&entry.destination)?;
    if r.source_removed || r.source_dir_removed {
        check_parents(&entry.source)?;
    }
    if let Some(backup) = &r.backup {
        check_parents(backup)?;
    }
    Ok(())
}
/// Un parent recréé doit toujours appartenir à la restauration avant de modifier ses propriétés.
fn check_restored_directory(entry: &Entry, record: &Record) -> Result<(), String> {
    restored_directory_owner(entry, record).map(|_| ())
}
/// Fournit l’identité qui autorise la restauration des propriétés, distincte des propriétés d’origine.
fn restored_directory_owner<'a>(entry: &Entry, record: &'a Record) -> Result<&'a Stamp, String> {
    check_parents(&entry.source)?;
    record
        .source_stamp
        .as_ref()
        .filter(|stamp| stamp.matches(&entry.source))
        .or_else(|| {
            record
                .restored_source
                .as_ref()
                .filter(|stamp| stamp.matches(&entry.source))
        })
        .ok_or_else(|| {
            format!(
                "Source folder recreated by another action: {}",
                entry.source.display()
            )
        })
}

/// Vérifie les résultats, sauvegardes et sources avant les modifications de restauration.
/// Une erreur conserve les fichiers litigieux au lieu de tenter de les écraser.
pub(super) fn preflight(entry: &Entry) -> Result<(), String> {
    let Some(r) = &entry.undo else { return Ok(()) };
    if r.reverted {
        return Ok(());
    }
    check_paths(entry, r)?;
    if r.source_dir_removed && exists(&entry.source) {
        check_restored_directory(entry, r)?;
    }
    let output = check_output(entry, r)?;
    check_backup(entry, r)?;
    if r.source_removed && !exists(&entry.source) {
        if let Some(stamp) = &r.source_stamp {
            stamp.volume(&entry.source)?;
        }
        if !output {
            return Err("Restoration refused: a moved file is missing".into());
        }
    }
    if r.source_removed
        && exists(&entry.source)
        && !r
            .source_stamp
            .as_ref()
            .is_some_and(|s| s.matches(&entry.source))
        && !r
            .restored_source
            .as_ref()
            .is_some_and(|s| s.matches(&entry.source))
    {
        return Err(format!(
            "The source was recreated or modified, kept: {}",
            entry.source.display()
        ));
    }
    check_restored_source(entry, r)?;
    Ok(())
}
/// Recrée un dossier source supprimé par un déplacement, en journalisant
/// un emplacement privé de restauration avant sa publication.
pub(super) fn restore_directory(
    entry: &mut Entry,
    save: &mut impl FnMut(&Entry) -> Result<(), String>,
) -> Result<(), String> {
    let Some(mut r) = entry.undo.clone() else {
        return Ok(());
    };
    if !r.source_dir_removed || r.reverted {
        return Ok(());
    }
    if exists(&entry.source) {
        if r.source_stamp
            .as_ref()
            .is_some_and(|s| s.matches(&entry.source))
            || r.restored_source
                .as_ref()
                .is_some_and(|s| s.matches(&entry.source))
        {
            return Ok(());
        }
        return Err(format!(
            "Source folder recreated by another action: {}",
            entry.source.display()
        ));
    }
    if let Some(stamp) = &r.source_stamp {
        stamp.volume(&entry.source)?;
    }
    cleanup_staging(&r)?;
    safe_parents(&entry.source)?;
    let temp = private_directory(
        entry.source.parent().ok_or("Missing parent")?,
        "restore-dir",
    )?;
    let stamp = Stamp::read(&temp)?;
    let cleanup = Temp::new(temp.clone(), stamp.clone());
    // Ce nouveau dossier devient la source du lot : la suite du déplacement doit le reconnaître.
    entry.identity = (stamp.dev, stamp.ino);
    r.restore_staging = Some(temp.clone());
    r.restored_source = Some(stamp);
    persist(entry, &r, save)?;
    // Un dossier fusionné dans un dossier existant n’a pas créé ce dernier : ses étiquettes sont étrangères.
    if r.result.is_some() {
        if let (Ok(kept), Ok(restored)) =
            (fs::File::open(&entry.destination), fs::File::open(&temp))
        {
            properties::copy_user_attributes(&kept, &restored);
        }
    }
    cleanup.check()?;
    let source = entry.source.clone();
    publish_new_with(&temp, &source, |meta| {
        r.restored_source =
            Some(Stamp::from_metadata(&source, meta).map_err(std::io::Error::other)?);
        persist(entry, &r, save).map_err(std::io::Error::other)
    })
    .map_err(|e| e.to_string())?;
    sync_parent(&entry.source)?;
    // Keep directories writable until every child has been restored.
    Ok(())
}
/// Remet un fichier déplacé à sa source, retire la copie reconnue et restaure
/// l’ancienne destination sauvegardée. La restauration inter-volumes utilise une copie
/// contrôlée plutôt qu’un renommage impossible entre systèmes de fichiers.
pub(super) fn restore_file(
    entry: &mut Entry,
    save: &mut impl FnMut(&Entry) -> Result<(), String>,
) -> Result<(), String> {
    let Some(mut r) = entry.undo.clone() else {
        entry.state = TransferState::Undone;
        entry.cancel = false;
        entry.paused = false;
        return save(entry);
    };
    if r.reverted {
        return Ok(());
    }
    // Un journal de dossier en bloc existe avant la création de tous les parents cible.
    // Si le renommage n’a pas eu lieu (ou a déjà été défait), cette entrée n’a rien à retirer.
    if r.rename_move
        && r.backup.is_none()
        && r.staging.is_none()
        && fs::symlink_metadata(&entry.destination)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        && r.source_stamp
            .as_ref()
            .is_some_and(|stamp| stamp.matches(&entry.source))
    {
        r.reverted = true;
        entry.state = TransferState::Undone;
        entry.cancel = false;
        entry.paused = false;
        entry.error.clear();
        return persist(entry, &r, save);
    }
    safe_parents(&entry.destination)?;
    let mut output = check_output(entry, &r)?;
    if r.source_removed && !exists(&entry.source) {
        if !output {
            return Err(format!(
                "The copy to move back to its source is missing: {}",
                entry.destination.display()
            ));
        }
        if let Some(stamp) = &r.source_stamp {
            stamp.volume(&entry.source)?;
        }
        if r.rename_move {
            safe_parents(&entry.source)?;
            r.restored_source = r.result.clone();
            persist(entry, &r, save)?;
            check_output(entry, &r)?;
            fast_move::rename_local(&entry.destination, &entry.source)
                .map_err(|error| format!("Moving back failed; result kept: {error}"))?;
            sync_parent(&entry.source)?;
            sync_parent(&entry.destination)?;
            output = false;
        } else {
            cleanup_staging(&r)?;
            safe_parents(&entry.source)?;
            let dir = private_directory(
                entry.source.parent().ok_or("Source parent missing")?,
                "restore",
            )?;
            let _directory_cleanup = Temp::new(dir.clone(), Stamp::read(&dir)?);
            let temp = dir.join("file");
            let prepared = (|| {
                // Le descripteur reste ouvert jusqu’après le garde pour empêcher le recyclage de son inode.
                let (output_handle, cleanup) = if entry.kind == "link" {
                    symlink(
                        fs::read_link(&entry.destination).map_err(|e| e.to_string())?,
                        &temp,
                    )
                    .map_err(|e| e.to_string())?;
                    (None, Temp::new(temp.clone(), Stamp::read(&temp)?))
                } else {
                    let mut input = OpenOptions::new()
                        .read(true)
                        .custom_flags(0x20000 | 0x800)
                        .open(&entry.destination)
                        .map_err(|e| e.to_string())?;
                    let mut output = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(&temp)
                        .map_err(|e| e.to_string())?;
                    let cleanup = Temp::new(
                        temp.clone(),
                        Stamp::from_metadata(
                            &temp,
                            &output.metadata().map_err(|e| e.to_string())?,
                        )?,
                    );
                    // Journaliser avant de copier : un arrêt brutal pendant un gros fichier laisserait
                    // sinon une copie cachée que plus rien ne saurait retirer.
                    r.restore_staging = Some(temp.clone());
                    r.restored_source = Some(cleanup.stamp.clone());
                    persist(entry, &r, save)?;
                    std::io::copy(&mut input, &mut output).map_err(|e| e.to_string())?;
                    properties::copy_user_attributes(&input, &output);
                    cleanup.check()?;
                    if let Some(digest) = &r.digest {
                        if md5_file(&temp, None, |_| Ok(()))? != *digest {
                            return Err("Contents changed while moving back to the source".into());
                        }
                    }
                    (Some(output), cleanup)
                };
                cleanup.check()?;
                if let Some(stamp) = &r.source_stamp {
                    stamp.metadata(&temp, &cleanup.stamp)?;
                }
                // Un acquittement unique couvre aussi les permissions et dates restaurées.
                if let Some(output) = &output_handle {
                    output.sync_all().map_err(|e| e.to_string())?;
                }
                let staged_metadata = cleanup.check()?;
                r.restore_staging = Some(temp.clone());
                r.restored_source = Some(Stamp::from_metadata(&temp, &staged_metadata)?);
                persist(entry, &r, save)?;
                cleanup.check_version(&staged_metadata)?;
                let source = entry.source.clone();
                publish_new_with(&temp, &source, |meta| {
                    r.restored_source =
                        Some(Stamp::from_metadata(&source, meta).map_err(std::io::Error::other)?);
                    persist(entry, &r, save).map_err(std::io::Error::other)
                })
                .map_err(|e| format!("Existing source kept: {e}"))?;
                sync_parent(&entry.source)
            })();
            prepared?;
        }
    }
    if r.source_removed
        && !r
            .source_stamp
            .as_ref()
            .is_some_and(|s| s.matches(&entry.source))
        && !r
            .restored_source
            .as_ref()
            .is_some_and(|s| s.matches(&entry.source))
    {
        return Err(format!("Original not restored: {}", entry.source.display()));
    }
    // La copie de retour et sa sauvegarde du journal ont pu prendre du temps : revalider
    // les deux fichiers conservés avant de supprimer le seul résultat encore valide.
    check_paths(entry, &r)?;
    check_backup(entry, &r)?;
    check_restored_source(entry, &r)?;
    if output {
        check_output(entry, &r)?;
        fs::remove_file(&entry.destination).map_err(|e| e.to_string())?;
        sync_parent(&entry.destination)?;
    }
    if let Some(backup) = r.backup.clone() {
        if let Some(stamp) = &r.original {
            stamp.volume(&backup)?;
        }
        if exists(&backup) {
            own(
                &backup,
                r.original.as_ref().ok_or("Backup has no fingerprint")?,
            )?;
            let destination = entry.destination.clone();
            publish_new_with(&backup, &destination, |meta| {
                r.original =
                    Some(Stamp::from_metadata(&destination, meta).map_err(std::io::Error::other)?);
                persist(entry, &r, save).map_err(std::io::Error::other)
            })
            .map_err(|e| format!("Backup kept; restoration failed: {e}"))?;
            sync_parent(&entry.destination)?;
        }
        if let Some(parent) = backup.parent() {
            let _ = fs::remove_dir(parent);
        }
    }
    // L’étape n’est marquée terminée qu’après les restaurations et le nettoyage nécessaires.
    cleanup_staging(&r)?;
    r.reverted = true;
    entry.state = TransferState::Undone;
    entry.cancel = false;
    entry.paused = false;
    entry.error.clear();
    persist(entry, &r, save)
}
/// Retire uniquement un dossier cible créé par Gad et encore vide, puis restaure
/// les métadonnées source et marque cette étape comme terminée.
pub(super) fn finish_directory(
    entry: &mut Entry,
    save: &mut impl FnMut(&Entry) -> Result<(), String>,
) -> Result<(), String> {
    let Some(mut r) = entry.undo.clone() else {
        entry.state = TransferState::Undone;
        entry.cancel = false;
        entry.paused = false;
        return save(entry);
    };
    if r.reverted {
        return Ok(());
    }
    if r.source_dir_removed {
        check_restored_directory(entry, &r)?;
    }
    if let Some(result) = &r.result {
        if exists(&entry.destination) {
            safe_parents(&entry.destination)?;
            own(&entry.destination, result)?;
            fs::remove_dir(&entry.destination)
                .map_err(|e| format!("Folder kept (it may contain new files): {e}"))?;
        }
    }
    if r.source_dir_removed {
        if let Some(original) = &r.source_stamp {
            original.metadata(&entry.source, restored_directory_owner(entry, &r)?)?;
        }
    }
    cleanup_staging(&r)?;
    r.reverted = true;
    entry.state = TransferState::Undone;
    entry.cancel = false;
    entry.paused = false;
    entry.error.clear();
    persist(entry, &r, save)
}
/// Supprime les temporaires reconnus par leur périphérique et inode.
/// La taille d’un fichier partiellement écrit peut légitimement avoir changé.
pub(super) fn cleanup_staging(r: &Record) -> Result<(), String> {
    for (path, stamp) in [
        (&r.staging, &r.staging_stamp),
        (&r.restore_staging, &r.restored_source),
    ] {
        if let (Some(path), Some(stamp)) = (path, stamp) {
            if exists(path) {
                // Partial data may have changed its size, but the inode must still be ours.
                let now = Stamp::read(path)?;
                if now.dev != stamp.dev || now.ino != stamp.ino || now.kind != stamp.kind {
                    // Le nôtre n’existe plus : laisser cet inconnu en place, sans bloquer
                    // la restauration ni l’effacement de l’historique.
                    continue;
                }
                if now.kind == "directory" {
                    fs::remove_dir(path)
                } else {
                    fs::remove_file(path)
                }
                .map_err(|e| e.to_string())?;
            }
            if let Some(parent) = path.parent() {
                if parent
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with(".gad-restore-"))
                {
                    let _ = fs::remove_dir(parent);
                }
            }
        }
    }
    Ok(())
}
/// Abandonne la possibilité de restauration en supprimant les sauvegardes et
/// temporaires reconnus, tout en conservant les fichiers finaux.
pub(super) fn discard(entry: &Entry) -> Result<(), String> {
    let Some(r) = &entry.undo else { return Ok(()) };
    if let Some(backup) = &r.backup {
        // Une sauvegarde absente, par exemple sur une clé retirée, n’a rien à supprimer :
        // seul l’historique est oublié. Le volume n’est contrôlé qu’avant une suppression.
        if exists(backup) {
            if let Some(stamp) = &r.original {
                stamp.volume(backup)?;
            }
            check_backup_file(backup, r)?;
            // Un arrêt entre la mise à l’écart de l’ancien fichier et la publication du nouveau
            // laisse cette sauvegarde comme seul exemplaire : la remettre en place.
            if entry.state != TransferState::Done && !exists(&entry.destination) {
                publish_new_with(backup, &entry.destination, |_| Ok(())).map_err(|error| {
                    format!("The previous file could not be put back, backup kept: {error}")
                })?;
                sync_parent(&entry.destination)?;
            } else {
                fs::remove_file(backup).map_err(|e| e.to_string())?;
            }
        }
        if let Some(parent) = backup.parent() {
            let _ = fs::remove_dir(parent);
        }
    }
    cleanup_staging(r)
}

/// Rétablit les métadonnées des parents recréés pour une restauration partielle
/// sans supprimer les dossiers cible qui contiennent encore des voisins.
pub(super) fn restore_parent_metadata(entry: &Entry) -> Result<(), String> {
    if let Some(record) = &entry.undo {
        if record.source_dir_removed {
            check_restored_directory(entry, record)?;
            if let Some(stamp) = &record.source_stamp {
                stamp.metadata(&entry.source, restored_directory_owner(entry, record)?)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// Une substitution avant ou après ouverture ne doit changer ni les droits ni la date d’un fichier étranger.
    fn metadata_restoration_rejects_replacements_at_pin_boundary() {
        for link in [false, true] {
            for after in [true, false] {
                let root = private_directory(&std::env::temp_dir(), "metadata-swap-test").unwrap();
                let path = root.join("restored");
                let foreign = root.join("foreign");
                fs::write(&path, b"owned").unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
                let desired = Stamp::read(&path).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
                fs::write(&foreign, b"foreign").unwrap();
                fs::set_permissions(&foreign, fs::Permissions::from_mode(0o600)).unwrap();
                let handle = fs::File::open(&foreign).unwrap();
                let before = handle.metadata().unwrap();
                let replace = || {
                    fs::rename(&path, root.join("parked")).unwrap();
                    if link {
                        symlink(&foreign, &path).unwrap();
                    } else {
                        fs::rename(&foreign, &path).unwrap();
                    }
                };
                if !after {
                    replace();
                }
                let result = desired.metadata_with(&path, &desired, || {
                    if after {
                        replace();
                    }
                });
                let now = handle.metadata().unwrap();
                fs::remove_dir_all(&root).unwrap();
                assert!(
                    result.is_err(),
                    "Replaced target accepted: link={link}, after_pin={after}"
                );
                assert_eq!(now.mode(), before.mode());
                assert_eq!(now.modified().unwrap(), before.modified().unwrap());
            }
        }
    }

    #[test]
    /// Après application des propriétés, une répétition doit accepter aussi les modes sans lecture.
    fn metadata_restoration_is_idempotent_without_read_permission() {
        for directory in [false, true] {
            let root =
                private_directory(&std::env::temp_dir(), "metadata-idempotent-test").unwrap();
            let path = root.join("restored");
            if directory {
                fs::create_dir(&path).unwrap();
            } else {
                fs::write(&path, b"contents").unwrap();
            }
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            let stamp = Stamp::read(&path).unwrap();
            let result = stamp.metadata(&path, &stamp);
            let mode = fs::symlink_metadata(&path).unwrap().mode() & 0o7777;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            fs::remove_dir_all(root).unwrap();
            assert!(result.is_ok(), "directory={directory}: {result:?}");
            assert_eq!(mode, 0);
        }
    }

    #[test]
    /// Rétablir des permissions sans lecture ne doit pas empêcher la restauration de la date.
    fn metadata_restoration_accepts_restrictive_modes() {
        let root = private_directory(&std::env::temp_dir(), "metadata-test").unwrap();
        let path = root.join("restored");
        for mode in [0o000, 0o200, 0o400, 0o600] {
            fs::write(&path, b"contents").unwrap();
            let date = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
            fs::File::open(&path).unwrap().set_modified(date).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            let stamp = Stamp::read(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            fs::File::open(&path)
                .unwrap()
                .set_modified(SystemTime::now())
                .unwrap();
            let result = stamp.metadata(&path, &stamp);
            let restored = fs::metadata(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            fs::remove_file(&path).unwrap();
            if result.is_err() {
                fs::remove_dir(&root).unwrap();
            }
            assert!(result.is_ok(), "mode={mode:o}: {result:?}");
            assert_eq!(restored.mode() & 0o777, mode);
            assert_eq!(restored.modified().unwrap(), date);
        }
        fs::remove_dir(root).unwrap();
    }
}
