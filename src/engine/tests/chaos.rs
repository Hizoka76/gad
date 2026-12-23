//! Commandes aléatoires reproductibles : aucune suite ne doit bloquer la file ni abîmer un fichier.
use super::*;

/// Générateur minimal : une graine affichée suffit à rejouer un échec.
struct Dice(u64);
impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % sides
    }
}
fn content(job: usize, file: usize) -> Vec<u8> {
    let size = [0, 5, 70_000, 900_000][(job + file) % 4];
    (0..size).map(|n| (n * 7 + job * 31 + file) as u8).collect()
}
/// Lit l’arbre complet, y compris les temporaires oubliés.
fn files(root: &Path) -> Vec<PathBuf> {
    let mut pending = vec![root.to_path_buf()];
    let mut found = Vec::new();
    while let Some(folder) = pending.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                found.push(path);
            }
        }
    }
    found
}
/// Résumé lisible d’un blocage : état et drapeaux de chaque ligne.
fn summary(status: &Value) -> String {
    let flags = |value: &Value| {
        [
            "cancel",
            "paused",
            "hidden",
            "resumed",
            "undo_requested",
            "start_required",
        ]
        .into_iter()
        .filter(|flag| value[*flag] == true)
        .collect::<Vec<_>>()
        .join(",")
    };
    let mut text = format!("paused={} {}\n", status["paused"], status["diagnostics"]);
    for job in status["jobs"].as_array().unwrap() {
        text += &format!(
            "job {} {} [{}] {}\n",
            job["id"],
            job["state"],
            flags(job),
            job["error"]
        );
        for entry in job["entries"].as_array().unwrap() {
            text += &format!(
                "   {} {} [{}] {}/{} {}\n",
                entry["kind"],
                entry["state"],
                flags(entry),
                entry["copied"],
                entry["size"],
                entry["error"]
            );
        }
    }
    text
}
/// Nom vide laissé par un arrêt entre la création du temporaire et son inscription au journal.
fn abandoned(root: &Path, path: &Path) -> bool {
    root.join("killed").exists()
        && (path.to_str().unwrap().ends_with(".part")
            || path.to_str().unwrap().contains("/.gad-restore-"))
        && fs::metadata(path).unwrap().len() == 0
}
/// Refus explicites et volontaires après un arrêt brutal ou un dossier recréé : les fichiers concernés sont gardés.
fn refused(root: &Path, job: &Value) -> bool {
    let error = job["error"].as_str().unwrap();
    let recreated = (0..4).any(|index| {
        let folder = root.join(format!("in/job{index}"));
        root.join(format!("recreated{index}")).exists()
            && error.contains("Source folder recreated by another action")
            && error.contains(folder.to_str().unwrap())
    });
    recreated
        || root.join("killed").exists()
            && (error.contains("rename interrupted before the journal was saved")
                || (error.contains("Folder kept")
                    && files(&root.join("dest"))
                        .iter()
                        .any(|path| abandoned(root, path))))
}
/// Ces graines laissent des conflits en attente, répondus au hasard puis à la fin.
fn asks(seed: u64) -> bool {
    seed % 12 == 5
}
/// Ces graines font disparaître puis revenir des fichiers source.
fn vanishes(seed: u64) -> bool {
    seed % 5 == 4
}
/// Écarte un fichier source encore présent, sans changer son inode.
fn hide(root: &Path, dice: &mut Dice) {
    let (job, file) = (dice.roll(4), dice.roll(4));
    let folder = if file < 2 { "" } else { "deep/" };
    let source = root.join(format!("in/job{job}/{folder}f{file}"));
    fs::create_dir_all(root.join("held")).unwrap();
    let _ = fs::rename(source, root.join(format!("held/{job}-{file}")));
}
/// Rend tous les fichiers écartés à leur place d’origine.
fn give_back(root: &Path) {
    let Ok(held) = fs::read_dir(root.join("held")) else {
        return;
    };
    for entry in held {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        let (job, file) = name.split_once('-').unwrap();
        let folder = if file < "2" { "" } else { "deep/" };
        let source = root.join(format!("in/job{job}/{folder}f{file}"));
        // Un dossier déjà déplacé puis recréé ici appartient au test : Gad doit refuser d’y toucher.
        if !source.parent().unwrap().exists() {
            fs::create_dir_all(source.parent().unwrap()).unwrap();
            fs::write(root.join(format!("recreated{job}")), b"").unwrap();
        }
        if source.exists() {
            // Écarté juste avant son retrait par un déplacement, il a été rendu depuis la copie.
            assert!(
                fs::read(&source).unwrap() == fs::read(entry.path()).unwrap(),
                "{source:?}"
            );
            fs::remove_file(entry.path()).unwrap();
            continue;
        }
        fs::rename(entry.path(), source).unwrap();
    }
}
/// Répond aux conflits affichés sans jamais remplacer le fichier déjà présent.
fn answer(engine: &Engine, status: &Value) {
    for job in status["jobs"].as_array().unwrap() {
        for (index, entry) in job["entries"].as_array().unwrap().iter().enumerate() {
            if entry["state"] == "conflict" {
                let _ = engine.request(
                    &json!({"command":"resolve","id":job["id"],"index":index,"action":"rename"})
                        .to_string(),
                );
            }
        }
    }
}
/// Partagé par le processus tué et par celui qui reprend son travail.
fn is_move(seed: u64, job: usize) -> bool {
    match seed % 4 {
        0 => true,
        1 => job % 2 == 0,
        _ => false,
    }
}
fn play(seed: u64) {
    let f = Fixture::large();
    let engine = disturb(seed, &f.0);
    finish(seed, &f.0, &engine);
}
/// Lance les lots puis envoie des commandes au hasard.
fn disturb(seed: u64, root: &Path) -> Engine {
    let mut dice = Dice(seed * 0x9E37_79B9 + 1);
    let engine = Engine::persistent(root.join("journal/state.json")).unwrap();
    engine
        .request(
            &json!({"command":"configure","rate_limit":8000000,
                "verify_md5":seed % 4 == 1,"verify_fast_move":seed % 2 == 0,
                "verify_properties":seed % 5 == 2,"verify_space":seed % 7 == 3,
                "conflict_policy":if asks(seed) {"ask"} else {"rename"},"resume_interrupted":true,"keep_history":true})
            .to_string(),
        )
        .unwrap();
    // Des noms déjà occupés à destination ne doivent jamais être écrasés. Créés avant
    // les demandes : une machine chargée laisserait sinon Gad occuper ces noms le premier.
    let occupied = root.join("dest/job1/f0");
    if seed % 6 == 5 {
        fs::create_dir_all(occupied.parent().unwrap()).unwrap();
        fs::write(&occupied, b"mine").unwrap();
    }
    for job in 0..4 {
        let folder = root.join(format!("in/job{job}/deep"));
        fs::create_dir_all(&folder).unwrap();
        for file in 0..4 {
            let parent = if file < 2 {
                folder.parent().unwrap()
            } else {
                &folder
            };
            fs::write(parent.join(format!("f{file}")), content(job, file)).unwrap();
        }
        fs::write(root.join(format!("ready{job}")), b"").unwrap();
        engine.request(&json!({"command":"enqueue","mode":if is_move(seed, job) {"move"} else {"copy"},"sources":[root.join(format!("in/job{job}"))],"destination":root.join("dest")}).to_string()).unwrap();
    }
    for _ in 0..45 {
        let status = engine.request(r#"{"command":"status"}"#).unwrap();
        let jobs = status["jobs"].as_array().unwrap();
        if !jobs.is_empty() {
            let job = &jobs[dice.roll(jobs.len() as u64) as usize];
            let count = job["entries"].as_array().unwrap().len() as u64;
            let whole = count == 0 || dice.roll(3) == 0;
            let command = [
                "pause_selection",
                "pause_selection",
                "pause_selection",
                "reorder",
                "cancel_selection",
                "retry_selection",
                "undo_selection",
                "delete_selection",
                "pause",
                "pause",
                "retry_errors",
            ][dice.roll(11) as usize];
            if command == "reorder" {
                let row = json!({"job":job["id"],"index":dice.roll(count + 1) as i64 - 1});
                let action = ["next", "up", "down"][dice.roll(3) as usize];
                let _ = engine.request(
                    &json!({"command":"reorder_rows","rows":[row],"action":action}).to_string(),
                );
                continue;
            }
            let mut request = json!({"command":command,"jobs":[],"entries":[]});
            request["paused"] = json!(dice.roll(2) == 0);
            if whole {
                request["jobs"] = json!([job["id"]]);
            } else {
                request["entries"] = json!([{"job":job["id"],"index":dice.roll(count)}]);
            }
            // Un refus explicite est permis ; seul l’état final compte.
            let _ = engine.request(&request.to_string());
        }
        if asks(seed) && dice.roll(8) == 0 {
            answer(&engine, &status);
        }
        if vanishes(seed) {
            match dice.roll(12) {
                0 | 1 => hide(root, &mut dice),
                2 => give_back(root),
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(dice.roll(12)));
    }
    engine
}
/// Toute pause levée, attend que la file se vide.
fn drain(seed: u64, engine: &Engine) {
    // Toute pause levée, la file doit se vider entièrement.
    let clock = std::time::Instant::now();
    engine
        .request(r#"{"command":"configure","rate_limit":0}"#)
        .unwrap();
    loop {
        let status = engine.request(r#"{"command":"status"}"#).unwrap();
        let jobs = status["jobs"].as_array().unwrap();
        let busy = jobs
            .iter()
            .filter(|job| {
                !["done", "cancelled", "error", "undone", "undo_error"]
                    .contains(&job["state"].as_str().unwrap())
            })
            .map(|job| job["id"].clone())
            .collect::<Vec<_>>();
        if busy.is_empty() {
            break;
        }
        answer(engine, &status);
        engine
            .request(r#"{"command":"pause","paused":false}"#)
            .unwrap();
        let resumed = engine.request(
            &json!({"command":"pause_selection","jobs":busy,"entries":[],"paused":false})
                .to_string(),
        );
        assert!(
            clock.elapsed() < Duration::from_secs(10),
            "seed {seed}: {resumed:?}\n{}",
            summary(&status)
        );
        thread::sleep(Duration::from_millis(5));
    }
}
/// Libère la file, attend sa fin puis contrôle chaque fichier.
fn finish(seed: u64, root: &Path, engine: &Engine) {
    let occupied = root.join("dest/job1/f0");
    drain(seed, engine);
    if vanishes(seed) {
        // Les sources revenues, une relance ordinaire doit suffire à finir chaque lot.
        give_back(root);
        for _ in 0..4 {
            let status = engine.request(r#"{"command":"status"}"#).unwrap();
            for job in status["jobs"].as_array().unwrap() {
                if ["error", "undo_error"].contains(&job["state"].as_str().unwrap()) {
                    let send = |command: &str| {
                        engine.request(
                            &json!({"command":command,"jobs":[job["id"]],"entries":[]}).to_string(),
                        )
                    };
                    let _ = send("retry_errors").or_else(|_| send("undo_selection"));
                }
            }
            drain(seed, engine);
        }
    }
    let mut status = engine.request(r#"{"command":"status"}"#).unwrap();
    // Un lot déjà annulé lors de l’arrêt brutal n’est pas repris : suivre le conseil affiché.
    for job in status["jobs"].as_array().unwrap().clone() {
        if job["state"] == "error" && job["error"].as_str().unwrap().contains("Use Cancellation") {
            let id = job["id"].as_u64().unwrap();
            engine
                .request(&json!({"command":"undo_selection","jobs":[id],"entries":[]}).to_string())
                .unwrap();
            status = wait(engine, |s| {
                s["jobs"].as_array().unwrap().iter().any(|job| {
                    job["id"] == id
                        && ["undone", "undo_error"].contains(&job["state"].as_str().unwrap())
                })
            });
        }
    }
    for job in status["jobs"].as_array().unwrap() {
        // Un lot annoncé fini ne doit garder aucune ligne oubliée en attente.
        assert!(
            job["entries"].as_array().unwrap().iter().all(|entry| {
                ["done", "cancelled", "error", "undone", "skipped"]
                    .contains(&entry["state"].as_str().unwrap())
            }),
            "seed {seed}: {}",
            summary(&status)
        );
        assert!(
            refused(root, job)
                || !["error", "undo_error"].contains(&job["state"].as_str().unwrap()),
            "seed {seed}: {}",
            summary(&status)
        );
    }
    engine
        .request(r#"{"command":"clear"}"#)
        .unwrap_or_else(|error| {
            let state = engine.shared.state.lock().unwrap();
            let records = state
                .jobs
                .iter()
                .flat_map(|job| &job.entries)
                .filter_map(|entry| {
                    let record = serde_json::to_value(entry.undo.as_ref()?).unwrap();
                    let path = record["staging"].as_str()?.to_owned();
                    let now = fs::symlink_metadata(&path).ok()?;
                    Some(format!(
                        "{:?} {path} now {} {} bytes: {record}",
                        entry.state,
                        now.ino(),
                        now.len()
                    ))
                })
                .collect::<Vec<_>>();
            panic!("seed {seed}: {error}\n{}{records:#?}", summary(&status))
        });
    if seed % 6 == 5 {
        assert_eq!(fs::read(&occupied).unwrap(), b"mine", "seed {seed}");
        fs::remove_file(&occupied).unwrap();
        // La copie renommée reprend le nom attendu pour partager les contrôles suivants.
        let renamed = files(&root.join("dest"))
            .into_iter()
            .filter(|path| !abandoned(root, path))
            .filter(|path| path.parent() == occupied.parent())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with("f0")
            })
            .collect::<Vec<_>>();
        assert!(renamed.len() <= 1, "seed {seed}: {renamed:?}");
        if let Some(path) = renamed.first() {
            assert!(
                !path.to_str().unwrap().ends_with(".part"),
                "seed {seed}: {path:?}"
            );
            fs::rename(path, &occupied).unwrap();
        }
    }
    // Chaque fichier existe, intact, à sa source ou à sa destination ; aucun temporaire ne reste.
    for job in 0..4 {
        for file in 0..4 {
            let relative = if file < 2 {
                format!("job{job}/f{file}")
            } else {
                format!("job{job}/deep/f{file}")
            };
            let copies = ["in", "dest"]
                .iter()
                .map(|side| root.join(side).join(&relative))
                .filter(|path| path.exists())
                .collect::<Vec<_>>();
            assert!(!copies.is_empty(), "seed {seed}: {relative} lost");
            assert!(
                is_move(seed, job) || copies[0].starts_with(root.join("in")),
                "seed {seed}: {relative}"
            );
            for path in copies {
                assert!(
                    fs::read(&path).unwrap() == content(job, file),
                    "seed {seed}: {path:?}"
                );
            }
        }
    }
    for path in files(&root.join("dest"))
        .iter()
        .chain(&files(&root.join("in")))
    {
        // Tué entre la création du temporaire et son inscription au journal : un nom vide peut rester.
        if abandoned(root, path) {
            continue;
        }
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(
            name.len() == 2 && name.starts_with('f'),
            "seed {seed}: leftover {path:?} of {} bytes\n{}",
            fs::metadata(path).unwrap().len(),
            summary(&status)
        );
    }
    engine.request(r#"{"command":"shutdown"}"#).unwrap();
}
/// Un vrai SIGKILL : seul le journal écrit sur le disque permet de poursuivre.
fn play_killed(seed: u64) {
    use std::os::unix::process::ExitStatusExt;
    let f = Fixture::large();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "--ignored",
            "engine::tests::chaos::killed_process",
        ])
        .env("GAD_CHAOS_KILLED", seed.to_string())
        .env("GAD_CHAOS_ROOT", &f.0)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let clock = std::time::Instant::now();
    while !f.0.join("ready3").exists() && clock.elapsed() < Duration::from_secs(10) {
        thread::sleep(Duration::from_millis(1));
    }
    thread::sleep(Duration::from_millis(seed * 37 % 400));
    child.kill().unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(9), "seed {seed}");
    fs::write(f.0.join("killed"), b"").unwrap();
    if vanishes(seed) {
        hide(&f.0, &mut Dice(seed + 1));
    }
    let engine = Engine::persistent(f.0.join("journal/state.json")).unwrap();
    finish(seed, &f.0, &engine);
}
#[test]
#[ignore = "processus auxiliaire tué par le test parent"]
fn killed_process() {
    if let Ok(seed) = std::env::var("GAD_CHAOS_KILLED") {
        let root = PathBuf::from(std::env::var_os("GAD_CHAOS_ROOT").unwrap());
        let engine = disturb(seed.parse().unwrap(), &root);
        thread::sleep(Duration::from_secs(20));
        drop(engine);
    }
}
#[test]
/// Un arrêt brutal à un instant quelconque ne perd ni n’abîme aucun fichier.
fn killing_gad_during_random_commands_never_damages_files() {
    explore(play_killed);
}
#[test]
/// GAD_CHAOS_SEEDS élargit la recherche ; la suite ordinaire rejoue peu de graines.
fn random_commands_never_block_the_queue_or_damage_files() {
    explore(play);
}
fn explore(play: fn(u64)) {
    // Les scénarios passent l’essentiel de leur temps à attendre : les mener de front charge peu la machine.
    const LANES: u64 = 24;
    let first = std::env::var("GAD_CHAOS_FIRST")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0u64);
    let count = std::env::var("GAD_CHAOS_SEEDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(96u64);
    let failures = thread::scope(|scope| {
        (0..LANES)
            .map(|lane| {
                scope.spawn(move || {
                    (first..first + count)
                        .filter(|seed| seed % LANES == lane)
                        .filter(|seed| std::panic::catch_unwind(|| play(*seed)).is_err())
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .flat_map(|lane| lane.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert!(failures.is_empty(), "failing seeds: {failures:?}");
}
