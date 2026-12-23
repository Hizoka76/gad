//! Régressions de la revue du 23 décembre 2026.
use super::*;
use std::os::unix::fs::PermissionsExt;

/// Journal d’un arrêt brutal entre la mise à l’écart de l’ancien fichier et la publication du nouveau.
fn crashed_replacement() -> (ResumeFixture, PathBuf) {
    let f = ResumeFixture::new("copy", false, true);
    let folder = undo::private_directory(f.target.parent().unwrap(), "undo-review").unwrap();
    let backup = folder.join("original");
    let stamp = undo::Stamp::read(&f.target).unwrap();
    f.edit_journal(|state| {
        state["resume_interrupted"] = json!(false);
        let undo = &mut state["jobs"][0]["entries"][0]["undo"];
        undo["backup"] = json!(backup);
        undo["original"] = serde_json::to_value(&stamp).unwrap();
    });
    publish_new(&f.target, &backup).unwrap();
    (f, backup)
}

#[test]
/// Effacer l’historique ne doit jamais supprimer le seul exemplaire de l’ancien fichier.
fn clearing_an_interrupted_replacement_restores_the_only_copy() {
    for command in [
        r#"{"command":"clear"}"#,
        r#"{"command":"delete_selection","jobs":[1],"entries":[]}"#,
    ] {
        let (f, backup) = crashed_replacement();
        let engine = Engine::persistent(f.journal.clone()).unwrap();
        engine.request(command).unwrap();
        assert_eq!(fs::read(&f.target).unwrap(), b"ancienne destination");
        assert!(!backup.exists() && !backup.parent().unwrap().exists());
        engine.request(r#"{"command":"shutdown"}"#).unwrap();
    }
}

#[test]
/// Quitter sans historique conserve une opération interrompue, comme son chargement.
fn shutdown_without_history_keeps_an_interrupted_replacement() {
    let (f, backup) = crashed_replacement();
    f.edit_journal(|state| state["keep_history"] = json!(false));
    let engine = Engine::persistent(f.journal.clone()).unwrap();
    engine.request(r#"{"command":"shutdown"}"#).unwrap();
    assert_eq!(fs::read(&backup).unwrap(), b"ancienne destination");
    assert_eq!(journal::load(&f.journal).unwrap().0.jobs.len(), 1);
}

#[test]
/// Un résultat publié puis supprimé volontairement ne fait pas réapparaître l’ancien fichier.
fn clearing_a_finished_replacement_does_not_restore_a_deleted_result() {
    let f = Fixture::local();
    fs::write(f.0.join("a"), b"new").unwrap();
    fs::write(f.0.join("dest/a"), b"old").unwrap();
    let engine = Engine::persistent(f.0.join("journal/state.json")).unwrap();
    engine
        .request(
            &json!({"command":"enqueue","sources":[f.0.join("a")],"destination":f.0.join("dest")})
                .to_string(),
        )
        .unwrap();
    wait(&engine, |s| {
        s["jobs"][0]["entries"][0]["state"] == "conflict"
    });
    engine
        .request(r#"{"command":"resolve","id":1,"index":0,"action":"replace"}"#)
        .unwrap();
    wait(&engine, |s| s["jobs"][0]["state"] == "done");
    fs::remove_file(f.0.join("dest/a")).unwrap();
    engine.request(r#"{"command":"shutdown"}"#).unwrap();
    let engine = Engine::persistent(f.0.join("journal/state.json")).unwrap();
    engine.request(r#"{"command":"clear"}"#).unwrap();
    assert_eq!(fs::read_dir(f.0.join("dest")).unwrap().count(), 0);
    engine.request(r#"{"command":"shutdown"}"#).unwrap();
}

#[test]
/// Une décision donnée pour une ligne ensuite annulée ne répond pas au conflit suivant.
fn cancelled_conflict_decision_does_not_answer_the_next_one() {
    let f = Fixture::new();
    for name in ["a", "b"] {
        fs::write(f.0.join(name), format!("new-{name}")).unwrap();
        fs::write(f.0.join("dest").join(name), format!("old-{name}")).unwrap();
    }
    let engine = Engine::new();
    engine.request(&json!({"command":"enqueue","sources":[f.0.join("a"),f.0.join("b")],"destination":f.0.join("dest")}).to_string()).unwrap();
    wait(&engine, |s| {
        s["jobs"][0]["entries"][0]["state"] == "conflict"
    });
    for request in [
        r#"{"command":"pause","paused":true}"#,
        r#"{"command":"resolve","id":1,"index":0,"action":"replace"}"#,
        r#"{"command":"cancel_selection","jobs":[],"entries":[{"job":1,"index":0}]}"#,
        r#"{"command":"pause","paused":false}"#,
    ] {
        engine.request(request).unwrap();
    }
    wait(&engine, |s| {
        s["jobs"][0]["entries"][1]["state"] == "conflict"
    });
    assert_eq!(fs::read(f.0.join("dest/a")).unwrap(), b"old-a");
    assert_eq!(fs::read(f.0.join("dest/b")).unwrap(), b"old-b");
    engine
        .request(r#"{"command":"resolve","id":1,"index":1,"action":"replace"}"#)
        .unwrap();
    wait(&engine, |s| {
        terminal(s["jobs"][0]["state"].as_str().unwrap())
    });
    assert_eq!(fs::read(f.0.join("dest/b")).unwrap(), b"new-b");
}

#[test]
/// Un dossier privé reste privé ; le propriétaire garde l’accès pour recevoir les fichiers.
fn copied_folders_never_gain_group_or_other_permissions() {
    for (source, expected) in [
        (0o700, 0o700),
        (0o750, 0o750),
        (0o500, 0o700),
        (0o775, 0o775),
    ] {
        let f = Fixture::new();
        let folder = f.0.join("source/sub");
        fs::set_permissions(&folder, fs::Permissions::from_mode(source)).unwrap();
        let engine = Engine::new();
        f.enqueue(&engine);
        wait(&engine, |s| s["jobs"][0]["state"] == "done");
        let mode = fs::metadata(f.0.join("dest/source/sub")).unwrap().mode() & 0o777;
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(mode, expected, "{source:o}");
    }
}

#[test]
/// Une annulation reçue pendant la préparation d’une relance n’est pas écrasée par son résultat.
fn controls_received_while_preparing_a_retry_are_kept() {
    for command in ["cancel", "pause"] {
        let f = Fixture::local();
        let source = f.0.join("source/sub/été\n.txt");
        let entries = (0..30_000)
            .map(|index| json!({"source":source,"destination":f.0.join(format!("dest/f{index}")),"kind":"file","size":0,"copied":0,"verified":0,"state":"cancelled","cancel":true,"error":""}))
            .collect::<Vec<_>>();
        let mut job: Job = serde_json::from_value(json!({"id":1,"sources":[source],"destination":f.0.join("dest"),"mode":"copy","verify_md5":false,"state":"undoing","error":"","cancel":true,"undo_requested":true,"policy":"ask","entries":entries})).unwrap();
        job.retry_entries = Some((0..30_000).collect());
        let engine = Engine::unstarted(
            State {
                jobs: vec![job.clone().into()],
                ..State::default()
            },
            None,
        );
        let worker = {
            let engine = engine.clone();
            thread::spawn(move || engine.prepare_retry(&mut job))
        };
        loop {
            let mut state = engine.shared.state.lock().unwrap();
            assert_eq!(state.jobs[0].state, TransferState::Undoing, "too late");
            if !state.jobs[0].cancel {
                if command == "cancel" {
                    state.jobs[0].cancel = true;
                } else {
                    state.jobs[0].paused = true;
                    state.jobs[0].entries[3].paused = true;
                }
                break;
            }
        }
        worker.join().unwrap().unwrap();
        let state = engine.shared.state.lock().unwrap();
        let job = &state.jobs[0];
        assert_eq!(job.cancel, command == "cancel");
        assert_eq!(job.paused, command == "pause");
        assert_eq!(job.entries[3].paused, command == "pause");
        // L’ancienne annulation des lignes relancées est bien levée.
        assert!(job.entries.iter().all(|entry| !entry.cancel));
    }
}

#[test]
/// Un temporaire vide perdu lors d’une coupure recommence le fichier au lieu de bloquer la reprise.
fn resume_restarts_a_file_whose_empty_partial_was_lost() {
    let f = ResumeFixture::new("copy", false, false);
    f.edit_journal(|state| {
        let point = &mut state["jobs"][0]["entries"][0]["undo"]["resume"];
        point["bytes"] = json!(0);
        point["digest"] = json!(format!("{:x}", md5::compute([])));
    });
    fs::remove_file(&f.partial).unwrap();
    let engine = Engine::persistent(f.journal.clone()).unwrap();
    let state = wait(&engine, |s| {
        terminal(s["jobs"][0]["state"].as_str().unwrap())
    });
    assert_eq!(state["jobs"][0]["state"], "done", "{state}");
    assert_eq!(fs::read(&f.target).unwrap(), f.data);
    engine.request(r#"{"command":"shutdown"}"#).unwrap();
}

#[test]
/// « Garder les deux » utilise un suffixe neutre et conserve les extensions composées.
fn kept_names_are_language_neutral_and_keep_compound_extensions() {
    let f = Fixture::new();
    for (name, expected) in [
        ("a.tar.gz", "a (1).tar.gz"),
        ("photo.jpg", "photo (1).jpg"),
        (".profile", ".profile (1)"),
        ("v1.2.txt", "v1.2 (1).txt"),
        ("archive.TAR.XZ", "archive (1).TAR.XZ"),
        ("tar.gz", "tar (1).gz"),
    ] {
        assert_eq!(
            available_name(&f.0.join(name), |_| false).unwrap(),
            f.0.join(expected)
        );
    }
}

#[test]
/// La ligne « terminé » d’une copie est différée : la reprise reconnaît le fichier déjà publié.
fn resume_accepts_a_copy_published_just_before_the_crash() {
    for changed in [false, true] {
        let f = Fixture::local();
        let other = f.0.join("second.txt");
        fs::write(&other, b"second").unwrap();
        let journal = f.0.join("journal/state.json");
        let engine = Engine::persistent(journal.clone()).unwrap();
        engine
            .request(r#"{"command":"configure","resume_interrupted":true,"keep_history":true}"#)
            .unwrap();
        engine.request(&json!({"command":"enqueue","sources":[f.0.join("source/sub/été\n.txt"),other],"destination":f.0.join("dest")}).to_string()).unwrap();
        wait(&engine, |s| s["jobs"][0]["state"] == "done");
        engine.request(r#"{"command":"shutdown"}"#).unwrap();
        let mut state = serde_json::to_value(journal::load(&journal).unwrap().0).unwrap();
        // Arrêt après la première publication : le second fichier n’avait pas commencé.
        let job = &mut state["jobs"][0];
        job["state"] = json!("running");
        job["entries"][0]["state"] = json!("running");
        job["entries"][1]["state"] = json!("waiting");
        job["entries"][1]["undo"] = Value::Null;
        fs::remove_file(f.0.join("dest/second.txt")).unwrap();
        let published = f.0.join("dest/été\n.txt");
        if changed {
            fs::write(&published, b"modifie depuis").unwrap();
        }
        fs::write(&journal, serde_json::to_vec(&state).unwrap()).unwrap();
        fs::write(journal::log_path(&journal), b"").unwrap();
        let engine = Engine::persistent(journal).unwrap();
        let state = wait(&engine, |s| {
            terminal(s["jobs"][0]["state"].as_str().unwrap())
        });
        assert_eq!(state["jobs"][0]["state"] == "done", !changed, "{state}");
        assert_eq!(f.0.join("dest/second.txt").exists(), !changed);
        let contents: &[u8] = if changed {
            b"modifie depuis"
        } else {
            b"bonjour\0monde"
        };
        assert_eq!(fs::read(&published).unwrap(), contents);
        engine.request(r#"{"command":"shutdown"}"#).unwrap();
    }
}

fn enqueue(engine: &Engine, sources: &[PathBuf], destination: PathBuf, mode: &str) {
    engine
        .request(
            &json!({"command":"enqueue","sources":sources,"destination":destination,"mode":mode})
                .to_string(),
        )
        .unwrap();
}
fn mode(path: impl AsRef<Path>) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

#[test]
/// Copier un programme setuid ne donne pas les droits de la personne qui copie ; le déplacer les garde.
fn copies_drop_setuid_bits_but_moves_keep_them() {
    for (action, expected) in [("copy", 0o755), ("move", 0o6755)] {
        let f = Fixture::local();
        let tool = f.0.join("tool");
        fs::write(&tool, b"x").unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o6755)).unwrap();
        // Un disque différent impose une vraie copie, même pour un déplacement.
        let other = Fixture::new_in(&std::env::temp_dir());
        let engine = Engine::new();
        enqueue(&engine, &[tool], other.0.join("dest"), action);
        wait(&engine, |s| s["jobs"][0]["state"] == "done");
        assert_eq!(mode(other.0.join("dest/tool")), expected, "{action}");
    }
}

#[test]
/// Un dossier partagé transmet son groupe aux nouveaux dossiers, sans fausse alerte de propriétés.
fn new_folders_keep_the_inherited_setgid_bit() {
    let f = Fixture::local();
    fs::set_permissions(f.0.join("source"), fs::Permissions::from_mode(0o750)).unwrap();
    fs::set_permissions(f.0.join("dest"), fs::Permissions::from_mode(0o2775)).unwrap();
    let engine = Engine::new();
    engine
        .request(r#"{"command":"configure","verify_properties":true}"#)
        .unwrap();
    enqueue(&engine, &[f.0.join("source")], f.0.join("dest"), "copy");
    let state = wait(&engine, |s| s["jobs"][0]["state"] == "done");
    assert_eq!(mode(f.0.join("dest/source")), 0o2750);
    assert_eq!(
        state["jobs"][0]["entries"][0]["properties"]["status"], "ok",
        "{state}"
    );
}

#[test]
/// L’aperçu d’une duplication annonce le nom réellement créé.
fn simulation_names_compound_extensions_like_the_copy() {
    let f = Fixture::local();
    let archive = f.0.join("source/a.tar.gz");
    fs::write(&archive, b"x").unwrap();
    let engine = Engine::new();
    let ticket = engine.request(r#"{"command":"simulation_begin"}"#).unwrap();
    let request = |command: &str| {
        json!({"command":command,"id":ticket["id"],"sources":[archive],"destination":f.0.join("source"),"allow_duplication":true}).to_string()
    };
    let preview = engine.request(&request("simulate")).unwrap().to_string();
    engine.request(&request("enqueue")).unwrap();
    wait(&engine, |s| s["jobs"][0]["state"] == "done");
    assert!(f.0.join("source/a_copied1.tar.gz").exists());
    assert!(preview.contains("/a_copied1.tar.gz"), "{preview}");
}

#[test]
/// Un fichier vide ne réserve pas un bloc que le contrôle avant copie ne compte pas.
fn simulation_counts_no_space_for_empty_files() {
    let f = Fixture::local();
    fs::write(f.0.join("empty"), b"").unwrap();
    let engine = Engine::new();
    let ticket = engine.request(r#"{"command":"simulation_begin"}"#).unwrap();
    let preview = engine.request(&json!({"command":"simulate","id":ticket["id"],"sources":[f.0.join("empty")],"destination":f.0.join("dest")}).to_string()).unwrap().to_string();
    assert!(preview.contains(r#""required":0"#), "{preview}");
}

#[test]
/// Supprimer un lot pendant une restauration répond aussitôt ; sa sauvegarde est libérée ensuite.
fn deleting_during_a_restoration_never_waits() {
    for command in [
        r#"{"command":"delete_selection","jobs":[1],"entries":[]}"#,
        r#"{"command":"clear"}"#,
    ] {
        let f = Fixture::local();
        fs::write(f.0.join("a"), b"new").unwrap();
        fs::write(f.0.join("dest/a"), b"old").unwrap();
        let engine = Engine::persistent(f.0.join("journal/state.json")).unwrap();
        enqueue(&engine, &[f.0.join("a")], f.0.join("dest"), "copy");
        wait(&engine, |s| {
            s["jobs"][0]["entries"][0]["state"] == "conflict"
        });
        engine
            .request(r#"{"command":"resolve","id":1,"index":0,"action":"replace"}"#)
            .unwrap();
        wait(&engine, |s| s["jobs"][0]["state"] == "done");
        assert_eq!(fs::read_dir(f.0.join("dest")).unwrap().count(), 2);
        // Le verrou tenu ici est celui qu’une longue restauration conserve.
        let restoring = engine.shared.maintenance.lock().unwrap();
        let (sent, answered) = std::sync::mpsc::channel();
        let client = engine.clone();
        let request = thread::spawn(move || sent.send(client.request(command)).unwrap());
        let answer = answered.recv_timeout(Duration::from_secs(5));
        let hidden = engine.shared.state.lock().unwrap().jobs[0].entries[0].hidden;
        drop(restoring);
        request.join().unwrap();
        answer
            .expect("the request waited for the restoration")
            .unwrap();
        assert!(hidden);
        // Fin de restauration, telle que l’exécute le travailleur.
        engine.finish_deferred_cleanup();
        assert!(engine.shared.state.lock().unwrap().jobs.is_empty());
        assert_eq!(fs::read_dir(f.0.join("dest")).unwrap().count(), 1);
        assert_eq!(fs::read(f.0.join("dest/a")).unwrap(), b"new");
    }
}

#[test]
/// Une image disque creuse garde ses trous, son contenu et sa taille, même terminée par des zéros.
fn sparse_files_keep_their_holes() {
    use std::os::unix::fs::FileExt;
    let f = Fixture::local();
    let image = f.0.join("image");
    let size = 24 * 1024 * 1024 + 123;
    let file = fs::File::create(&image).unwrap();
    file.write_all_at(b"start", 0).unwrap();
    file.write_all_at(b"middle", 9 * 1024 * 1024 + 7).unwrap();
    file.set_len(size).unwrap();
    let engine = Engine::persistent(f.0.join("journal/state.json")).unwrap();
    engine
        .request(r#"{"command":"configure","verify_md5":true}"#)
        .unwrap();
    enqueue(
        &engine,
        std::slice::from_ref(&image),
        f.0.join("dest"),
        "copy",
    );
    let state = wait(&engine, |s| s["jobs"][0]["state"] == "done");
    assert_eq!(state["jobs"][0]["entries"][0]["copied"], size);
    let copy = fs::metadata(f.0.join("dest/image")).unwrap();
    assert_eq!(copy.len(), size);
    assert!(
        copy.blocks() * 512 < 1024 * 1024,
        "{} blocks",
        copy.blocks()
    );
    assert!(fs::read(&image).unwrap() == fs::read(f.0.join("dest/image")).unwrap());
}

#[test]
/// Les fichiers sélectionnés un à un partagent une réservation, sans doubler une demande intercalée.
fn neighbouring_branches_share_a_reservation_but_respect_the_order() {
    let f = Fixture::local();
    let engine = Engine::new();
    engine
        .request(r#"{"command":"pause","paused":true}"#)
        .unwrap();
    let files = |prefix: &str, count: usize| {
        (0..count)
            .map(|n| {
                let path = f.0.join(format!("{prefix}{n}"));
                fs::write(&path, b"x").unwrap();
                path
            })
            .collect::<Vec<_>>()
    };
    enqueue(&engine, &files("a", 3), f.0.join("dest"), "copy");
    enqueue(&engine, &files("b", 1), f.0.join("dest"), "copy");
    wait(&engine, |s| {
        s["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|j| j["state"] == "waiting")
    });
    // Le verrou est gardé jusqu’à la fin : aucun travailleur ne démarre pendant la lecture de l’ordre.
    let mut state = engine.shared.state.lock().unwrap();
    state.paused = false;
    let (rows, starts, _) = row_queue::branch(&mut state, 1);
    assert_eq!((rows, starts.len()), (vec![0, 1, 2], 3));
    // b0 est placé entre a0 et a1.
    let row = |job, index| row_queue::Key {
        job,
        index: Some(index),
    };
    state.row_order = vec![row(1, 0), row(2, 0), row(1, 1), row(1, 2)];
    state.row_layout = None;
    assert_eq!(row_queue::branch(&mut state, 1).0, [0]);
    state.jobs[0].entry_mut(0).unwrap().state = TransferState::Done;
    assert_eq!(row_queue::branch(&mut state, 1).0, [1, 2]);
    state.paused = true;
    assert!(row_queue::must_yield(&state, 1));
    state.paused = false;
    assert!(!row_queue::must_yield(&state, 1));
    state.jobs[1].undo_requested = true;
    assert!(row_queue::must_yield(&state, 1));
    state.jobs[1].undo_requested = false;
    state.paused = true;
}

#[test]
/// L’index des noms prévus suit les renommages et donne les mêmes réponses que le parcours complet.
fn planned_names_follow_renamed_rows() {
    let f = Fixture::local();
    let engine = Engine::new();
    engine
        .request(r#"{"command":"pause","paused":true}"#)
        .unwrap();
    enqueue(&engine, &[f.0.join("source")], f.0.join("dest"), "copy");
    wait(&engine, |s| s["jobs"][0]["state"] == "waiting");
    let last = engine.shared.state.lock().unwrap().jobs[0].entries.len() - 1;
    let planned = |path: &Path, current| {
        staging::queued(&mut engine.shared.state.lock().unwrap(), current, path)
    };
    let old = engine.shared.state.lock().unwrap().jobs[0].entries[last]
        .destination
        .clone();
    let new = old.with_file_name("renamed");
    assert!(planned(&old, (1, 0)) && !planned(&old, (1, last)) && !planned(&new, (1, 0)));
    let revision = engine.shared.state.lock().unwrap().jobs[0].full_revision();
    engine.set_destination(1, last, &new);
    assert_eq!(
        engine.shared.state.lock().unwrap().jobs[0].full_revision(),
        revision
    );
    assert!(planned(&new, (1, 0)) && !planned(&old, (1, 0)));
    engine.update(1, |job| job.entries[last].destination = old.clone());
    assert!(planned(&old, (1, 0)));
}

#[test]
/// Après un arrêt brutal au milieu d’un trou, la reprise complète le même fichier, toujours creux.
fn sparse_files_resume_after_a_crash() {
    use std::os::unix::fs::FileExt;
    let f = Fixture::large();
    let image = f.0.join("image");
    let size = 100 * 1024 * 1024 + 5;
    let file = fs::File::create(&image).unwrap();
    file.write_all_at(b"start", 0).unwrap();
    file.write_all_at(b"end", size - 3).unwrap();
    let journal = f.0.join("journal/state.json");
    let first = Engine::persistent(journal.clone()).unwrap();
    first
        .request(r#"{"command":"configure","rate_limit":104857600,"resume_interrupted":true}"#)
        .unwrap();
    enqueue(
        &first,
        std::slice::from_ref(&image),
        f.0.join("dest"),
        "copy",
    );
    // Un point de reprise est enregistré tous les 64 Mio ou toutes les deux secondes.
    wait(&first, |s| {
        s["jobs"][0]["entries"][0]["copied"].as_u64() > Some(66 << 20)
    });
    first
        .request(r#"{"command":"pause","paused":true}"#)
        .unwrap();
    thread::sleep(Duration::from_millis(100));
    // Le journal copié est celui que laisserait un arrêt à cet instant.
    let crashed = f.0.join("crashed/state.json");
    fs::create_dir(f.0.join("crashed")).unwrap();
    for extension in ["json", "json.wal"] {
        fs::copy(
            journal.with_extension(extension),
            crashed.with_extension(extension),
        )
        .unwrap();
    }
    let engine = Engine::persistent(crashed).unwrap();
    engine
        .request(r#"{"command":"pause","paused":false}"#)
        .unwrap();
    let state = wait(&engine, |s| s["jobs"][0]["state"] == "done");
    // Une machine chargée passe le délai avant le volume : le dernier point est alors plus tôt.
    let resumed = &state["jobs"][0]["entries"][0]["resumed_from"];
    assert!(resumed.as_u64() > Some(0), "{resumed}");
    let copy = fs::metadata(f.0.join("dest/image")).unwrap();
    assert!(copy.len() == size && copy.blocks() * 512 < 1024 * 1024);
    assert!(fs::read(&image).unwrap() == fs::read(f.0.join("dest/image")).unwrap());
    first.request(r#"{"command":"cancel_all"}"#).unwrap();
}

fn control(engine: &Engine, command: &str, jobs: &[u64], rows: &[(u64, usize)], paused: bool) {
    let rows = rows
        .iter()
        .map(|(job, index)| json!({"job":job,"index":index}))
        .collect::<Vec<_>>();
    engine
        .request(&json!({"command":command,"jobs":jobs,"entries":rows,"paused":paused}).to_string())
        .unwrap();
}
fn pause_queue(engine: &Engine, paused: bool) {
    engine
        .request(&json!({"command":"pause","paused":paused}).to_string())
        .unwrap();
}
/// Laisse aux travailleurs le temps de commettre une erreur visible.
fn settle(engine: &Engine) -> Value {
    thread::sleep(Duration::from_millis(150));
    engine.request(r#"{"command":"status"}"#).unwrap()
}

#[test]
/// Reprendre une ligne d’une file en pause ne reprend qu’elle, avec le dossier qui la reçoit.
fn resuming_one_row_leaves_the_rest_of_the_queue_paused() {
    for action in ["copy", "move"] {
        let f = Fixture::local();
        fs::write(f.0.join("source/other"), b"other").unwrap();
        fs::write(f.0.join("second"), b"second").unwrap();
        let engine = Engine::persistent(f.0.join("journal/state.json")).unwrap();
        pause_queue(&engine, true);
        enqueue(&engine, &[f.0.join("source")], f.0.join("dest"), action);
        enqueue(&engine, &[f.0.join("second")], f.0.join("dest"), action);
        let state = wait(&engine, |s| {
            s["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .all(|j| j["state"] == "waiting")
        });
        let row = state["jobs"][0]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .position(|e| e["source"].as_str().unwrap().contains("été"))
            .unwrap();
        control(&engine, "pause_selection", &[], &[(1, row)], false);
        wait(&engine, |s| s["jobs"][0]["entries"][row]["state"] == "done");
        let state = settle(&engine);
        assert_eq!(state["paused"], true);
        assert!(f.0.join("dest/source/sub/été\n.txt").exists());
        assert!(!f.0.join("dest/source/other").exists(), "{action}");
        assert!(!f.0.join("dest/second").exists());
        assert_eq!(state["jobs"][1]["state"], "waiting");
        // Un lot entier peut aussi avancer seul.
        control(&engine, "pause_selection", &[2], &[], false);
        wait(&engine, |s| s["jobs"][1]["state"] == "done");
        assert_eq!(settle(&engine)["jobs"][0]["state"], "waiting");
        pause_queue(&engine, false);
        wait(&engine, |s| s["jobs"][0]["state"] == "done");
        assert!(f.0.join("dest/source/other").exists());
        engine.request(r#"{"command":"shutdown"}"#).unwrap();
    }
}

#[test]
/// Une nouvelle pause globale suspend aussi la ligne qui avait été reprise seule.
fn a_new_global_pause_cancels_the_isolated_resume() {
    let f = Fixture::local();
    let engine = Engine::new();
    fs::write(f.0.join("big"), vec![7; 4 << 20]).unwrap();
    engine
        .request(r#"{"command":"configure","rate_limit":1048576}"#)
        .unwrap();
    pause_queue(&engine, true);
    enqueue(&engine, &[f.0.join("big")], f.0.join("dest"), "copy");
    wait(&engine, |s| s["jobs"][0]["state"] == "waiting");
    control(&engine, "pause_selection", &[], &[(1, 0)], false);
    wait(&engine, |s| {
        s["jobs"][0]["entries"][0]["copied"].as_u64() > Some(0)
    });
    pause_queue(&engine, true);
    let first = settle(&engine)["jobs"][0]["entries"][0]["copied"].clone();
    let second = settle(&engine)["jobs"][0]["entries"][0]["copied"].clone();
    assert_eq!(first, second);
    engine.request(r#"{"command":"cancel_all"}"#).unwrap();
    wait(&engine, |s| s["jobs"][0]["state"] == "cancelled");
}

/// Un gros fichier suspendu en pleine copie, suivi d’un petit dans le même lot et d’un autre lot.
fn suspended_copy(verify_md5: bool) -> (Fixture, Engine, Vec<u8>) {
    let f = Fixture::local();
    let data = (0..24u32 << 20)
        .map(|n| (n % 251) as u8)
        .collect::<Vec<_>>();
    fs::write(f.0.join("big"), &data).unwrap();
    fs::write(f.0.join("small"), b"small").unwrap();
    fs::write(f.0.join("third"), b"third").unwrap();
    let engine = Engine::persistent(f.0.join("journal/state.json")).unwrap();
    engine
        .request(
            &json!({"command":"configure","rate_limit":20 << 20,"verify_md5":verify_md5})
                .to_string(),
        )
        .unwrap();
    enqueue(
        &engine,
        &[f.0.join("big"), f.0.join("small")],
        f.0.join("dest"),
        "copy",
    );
    enqueue(&engine, &[f.0.join("third")], f.0.join("dest"), "copy");
    wait(&engine, |s| {
        s["jobs"][0]["entries"][0]["copied"].as_u64() > Some(2 << 20)
    });
    pause_queue(&engine, true);
    (f, engine, data)
}

#[test]
/// Un fichier suspendu ne bloque ni son lot ni les autres, et garde ses octets déjà copiés.
fn a_suspended_copy_yields_to_the_resumed_row_and_keeps_its_bytes() {
    let (f, engine, data) = suspended_copy(false);
    control(&engine, "pause_selection", &[], &[(1, 1)], false);
    wait(&engine, |s| s["jobs"][0]["entries"][1]["state"] == "done");
    control(&engine, "pause_selection", &[], &[(2, 0)], false);
    wait(&engine, |s| s["jobs"][1]["state"] == "done");
    let state = settle(&engine);
    assert_eq!(state["jobs"][0]["entries"][0]["state"], "waiting");
    assert!(!f.0.join("dest/big").exists() && f.0.join("dest/big.part").exists());
    let kept = state["jobs"][0]["entries"][0]["copied"].as_u64().unwrap();
    assert!(kept > 2 << 20, "{kept}");
    pause_queue(&engine, false);
    let state = wait(&engine, |s| s["jobs"][0]["state"] == "done");
    assert_eq!(state["jobs"][0]["entries"][0]["resumed_from"], kept);
    assert!(fs::read(f.0.join("dest/big")).unwrap() == data);
    assert!(!f.0.join("dest/big.part").exists());
    engine.request(r#"{"command":"shutdown"}"#).unwrap();
}

#[test]
/// Reprendre le fichier suspendu lui-même le termine sans toucher aux suivants.
fn resuming_the_suspended_copy_finishes_only_that_file() {
    let (f, engine, data) = suspended_copy(true);
    control(&engine, "pause_selection", &[], &[(1, 0)], false);
    wait(&engine, |s| s["jobs"][0]["entries"][0]["state"] == "done");
    settle(&engine);
    assert!(fs::read(f.0.join("dest/big")).unwrap() == data);
    assert!(!f.0.join("dest/small").exists() && !f.0.join("dest/third").exists());
    engine.request(r#"{"command":"cancel_all"}"#).unwrap();
}

#[test]
/// Annuler un fichier mis de côté retire son temporaire et laisse la source.
fn a_yielded_copy_can_be_cancelled_and_restored() {
    let (f, engine, data) = suspended_copy(false);
    control(&engine, "pause_selection", &[], &[(2, 0)], false);
    wait(&engine, |s| s["jobs"][1]["state"] == "done");
    engine
        .request(r#"{"command":"undo_selection","jobs":[1],"entries":[]}"#)
        .unwrap();
    wait(&engine, |s| s["jobs"][0]["state"] == "undone");
    assert!(!f.0.join("dest/big.part").exists() && !f.0.join("dest/big").exists());
    assert!(fs::read(f.0.join("big")).unwrap() == data);
}

#[test]
/// Réactiver une ligne annulée d’une file en pause ne relance qu’elle.
fn retrying_one_cancelled_row_keeps_the_queue_paused() {
    let f = Fixture::local();
    for name in ["a", "b", "c"] {
        fs::write(f.0.join(name), name).unwrap();
    }
    let engine = Engine::new();
    pause_queue(&engine, true);
    enqueue(
        &engine,
        &[f.0.join("a"), f.0.join("b")],
        f.0.join("dest"),
        "copy",
    );
    enqueue(&engine, &[f.0.join("c")], f.0.join("dest"), "copy");
    wait(&engine, |s| s["jobs"][1]["state"] == "waiting");
    control(&engine, "cancel_selection", &[1], &[], false);
    wait(&engine, |s| s["jobs"][0]["state"] == "cancelled");
    control(&engine, "retry_selection", &[], &[(1, 0)], false);
    wait(&engine, |s| s["jobs"][0]["entries"][0]["state"] == "done");
    let state = settle(&engine);
    assert_eq!(state["paused"], true);
    assert!(f.0.join("dest/a").exists());
    assert!(!f.0.join("dest/b").exists() && !f.0.join("dest/c").exists());
}

#[test]
/// Restaurer une ligne terminée d’un lot inachevé ne doit pas abandonner les fichiers restants.
fn restoring_one_row_lets_the_rest_of_the_batch_finish() {
    for action in ["copy", "move"] {
        let f = Fixture::local();
        fs::write(f.0.join("first"), b"first").unwrap();
        fs::write(f.0.join("big"), vec![7; 6 << 20]).unwrap();
        fs::write(f.0.join("last"), b"last").unwrap();
        let engine = Engine::new();
        engine
            .request(
                &json!({"command":"configure","rate_limit":8 << 20,"verify_md5":true}).to_string(),
            )
            .unwrap();
        let sources = ["first", "big", "last"].map(|name| f.0.join(name));
        enqueue(&engine, &sources, f.0.join("dest"), action);
        wait(&engine, |s| {
            s["jobs"][0]["entries"][1]["copied"].as_u64() > Some(0)
        });
        // Même suspendu, le gros fichier ne doit pas faire attendre la restauration.
        control(&engine, "pause_selection", &[], &[(1, 1)], true);
        control(&engine, "undo_selection", &[], &[(1, 0)], false);
        wait(&engine, |s| s["jobs"][0]["entries"][0]["state"] == "undone");
        assert!(f.0.join("first").exists() && !f.0.join("dest/first").exists());
        wait(&engine, |s| s["jobs"][0]["state"] != "undoing");
        control(&engine, "pause_selection", &[], &[(1, 1)], false);
        let state = wait(&engine, |s| s["jobs"][0]["state"] == "done");
        assert_eq!(state["jobs"][0]["entries"][2]["state"], "done", "{action}");
        assert_eq!(fs::read(f.0.join("dest/last")).unwrap(), b"last");
        assert_eq!(fs::read(f.0.join("dest/big")).unwrap().len(), 6 << 20);
        assert_eq!(f.0.join("last").exists(), action == "copy");
    }
}

#[test]
/// Reprendre un fichier d’un dossier suspendu reprend aussi le dossier qui doit le recevoir.
fn resuming_a_file_inside_a_paused_folder_creates_its_folder() {
    let f = Fixture::local();
    fs::write(f.0.join("source/other"), b"other").unwrap();
    let engine = Engine::new();
    pause_queue(&engine, true);
    enqueue(&engine, &[f.0.join("source")], f.0.join("dest"), "copy");
    let state = wait(&engine, |s| s["jobs"][0]["state"] == "waiting");
    let row = state["jobs"][0]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .position(|e| e["source"].as_str().unwrap().ends_with("other"))
        .unwrap();
    control(&engine, "pause_selection", &[], &[(1, 0)], true);
    pause_queue(&engine, false);
    control(&engine, "pause_selection", &[], &[(1, row)], false);
    let state = wait(&engine, |s| {
        ["done", "error"].contains(&s["jobs"][0]["entries"][row]["state"].as_str().unwrap())
    });
    assert_eq!(state["jobs"][0]["entries"][row]["error"], "");
    assert_eq!(fs::read(f.0.join("dest/source/other")).unwrap(), b"other");
}

#[test]
/// Restaurer un fichier recrée son dossier source ; la fin du déplacement ne doit pas le refuser.
fn a_source_folder_recreated_by_a_restoration_is_not_an_error() {
    let f = Fixture::local();
    let folder = f.0.join("tree");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("a"), b"a").unwrap();
    fs::write(folder.join("b"), b"b").unwrap();
    let engine = Engine::new();
    engine
        .request(r#"{"command":"configure","verify_md5":true}"#)
        .unwrap();
    enqueue(
        &engine,
        std::slice::from_ref(&folder),
        f.0.join("dest"),
        "move",
    );
    wait(&engine, |s| s["jobs"][0]["state"] == "done");
    assert!(!folder.exists());
    control(&engine, "undo_selection", &[], &[(1, 1), (1, 2)], false);
    wait(&engine, |s| {
        s["jobs"][0]["entries"][1]["state"] == "undone" && s["jobs"][0]["state"] != "undoing"
    });
    assert_eq!(fs::read(folder.join("a")).unwrap(), b"a");
    // Reprendre le travail à l’identique : le lot repasse par le retrait des dossiers source.
    engine.update(1, |job| {
        for entry in &mut job.entries {
            if entry.kind == "directory" {
                entry.state = TransferState::Running;
            }
        }
        job.state = TransferState::Waiting;
    });
    engine.shared.wake.notify_all();
    let state = wait(&engine, |s| {
        terminal(s["jobs"][0]["state"].as_str().unwrap())
    });
    assert_eq!(state["jobs"][0]["state"], "done", "{state}");
    assert_eq!(fs::read(folder.join("a")).unwrap(), b"a");
}

#[test]
/// Un temporaire oublié par un arrêt brutal ne doit bloquer ni l’effacement ni la restauration.
fn a_forgotten_temporary_never_blocks_the_history() {
    let f = Fixture::local();
    let first = undo::private_directory(&f.0, "dir").unwrap();
    fs::remove_dir(&first).unwrap();
    assert_ne!(first, undo::private_directory(&f.0, "dir").unwrap());
    for command in [
        r#"{"command":"clear"}"#,
        r#"{"command":"undo_selection","jobs":[1],"entries":[]}"#,
    ] {
        let f = Fixture::local();
        let engine = Engine::new();
        enqueue(&engine, &[f.0.join("source")], f.0.join("dest"), "copy");
        wait(&engine, |s| s["jobs"][0]["state"] == "done");
        let used = engine.shared.state.lock().unwrap().jobs[0].entries[0]
            .undo
            .as_ref()
            .unwrap()
            .staging
            .clone()
            .unwrap();
        fs::create_dir(&used).unwrap();
        engine.request(command).unwrap();
        wait(&engine, |s| {
            s["jobs"].as_array().unwrap().is_empty() || s["jobs"][0]["state"] == "undone"
        });
        assert!(used.exists());
    }
}

/// États des lignes du premier lot, dans l’ordre.
fn rows(status: &Value) -> Vec<String> {
    status["jobs"][0]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["state"].as_str().unwrap().to_owned())
        .collect()
}
fn resolve(engine: &Engine, job: u64, index: usize, action: &str, all: bool) {
    engine
        .request(
            &json!({"command":"resolve","id":job,"index":index,"action":action,"all":all})
                .to_string(),
        )
        .unwrap();
}
fn finished(engine: &Engine) -> Value {
    wait(engine, |s| {
        terminal(s["jobs"][0]["state"].as_str().unwrap())
    })
}
fn limit(engine: &Engine, rate: u64) {
    engine
        .request(&json!({"command":"configure","rate_limit":rate}).to_string())
        .unwrap();
}

#[test]
/// Restaurer une ligne pendant un débranchement ne doit pas oublier le fichier interrompu.
fn restoring_a_row_keeps_the_file_waiting_for_its_device() {
    let f = Fixture::local();
    let source = f.0.join("usb");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("a"), b"a").unwrap();
    let contents = vec![5u8; 6 << 20];
    fs::write(source.join("big"), &contents).unwrap();
    let engine = Engine::new();
    pause_queue(&engine, true);
    enqueue(
        &engine,
        &["a", "big"].map(|name| source.join(name)),
        f.0.join("dest"),
        "copy",
    );
    wait(&engine, |s| s["jobs"][0]["state"] == "waiting");
    reconnect_guard(&engine, 1, source.clone());
    limit(&engine, 1 << 20);
    pause_queue(&engine, false);
    wait(&engine, |s| {
        s["jobs"][0]["entries"][1]["copied"].as_u64() > Some(0)
    });
    fs::rename(&source, f.0.join("offline")).unwrap();
    wait(&engine, |s| s["jobs"][0]["state"] == "device_waiting");
    control(&engine, "undo_selection", &[], &[(1, 0)], false);
    // Le volume manque toujours : la ligne attend de nouveau, sans que le lot se dise terminé.
    let state = wait(&engine, |s| {
        s["jobs"][0]["entries"][0]["state"] == "undone" && s["jobs"][0]["state"] == "device_waiting"
    });
    assert_eq!(rows(&state), ["undone", "device_waiting"]);
    limit(&engine, 0);
    fs::rename(f.0.join("offline"), &source).unwrap();
    let state = finished(&engine);
    assert_eq!(rows(&state), ["undone", "done"]);
    assert_eq!(fs::read(f.0.join("dest/big")).unwrap(), contents);
    assert!(!f.0.join("dest/a").exists() && !f.0.join("dest/big.part").exists());
}

#[test]
/// Une restauration refusée reste signalée sur sa ligne et laisse finir les autres fichiers.
fn a_refused_row_restoration_does_not_strand_the_others() {
    let f = Fixture::local();
    fs::write(f.0.join("first"), b"first").unwrap();
    fs::write(f.0.join("big"), vec![7; 6 << 20]).unwrap();
    fs::write(f.0.join("last"), b"last").unwrap();
    let engine = Engine::new();
    limit(&engine, 4 << 20);
    enqueue(
        &engine,
        &["first", "big", "last"].map(|name| f.0.join(name)),
        f.0.join("dest"),
        "copy",
    );
    wait(&engine, |s| {
        s["jobs"][0]["entries"][1]["copied"].as_u64() > Some(0)
    });
    fs::write(f.0.join("dest/first"), b"edited by user").unwrap();
    control(&engine, "undo_selection", &[], &[(1, 0)], false);
    limit(&engine, 0);
    let state = finished(&engine);
    assert_eq!(rows(&state), ["error", "done", "done"]);
    assert_eq!(state["jobs"][0]["state"], "error");
    assert!(state["jobs"][0]["entries"][0]["error"]
        .as_str()
        .unwrap()
        .contains("modified since the transfer"));
    assert_eq!(fs::read(f.0.join("dest/first")).unwrap(), b"edited by user");
    // Une fois le fichier gênant retiré, la même restauration aboutit.
    settle(&engine);
    fs::remove_file(f.0.join("dest/first")).unwrap();
    control(&engine, "undo_selection", &[], &[(1, 0)], false);
    let state = wait(&engine, |s| s["jobs"][0]["entries"][0]["state"] == "undone");
    assert_eq!(rows(&state), ["undone", "done", "done"]);
}

#[test]
/// Un ancien journal peut contenir un lot arrêté dont des lignes attendent encore : l’annuler les libère.
fn cancelling_a_stopped_batch_releases_its_waiting_rows() {
    for (jobs, entries) in [(vec![1], vec![]), (vec![], vec![(1, 1)])] {
        let f = Fixture::local();
        for name in ["a", "b"] {
            fs::write(f.0.join(name), name).unwrap();
        }
        let engine = Engine::new();
        pause_queue(&engine, true);
        enqueue(
            &engine,
            &["a", "b"].map(|name| f.0.join(name)),
            f.0.join("dest"),
            "copy",
        );
        wait(&engine, |s| s["jobs"][0]["state"] == "waiting");
        engine.update(1, |job| {
            job.state = TransferState::UndoError;
            job.entries[0].state = TransferState::Error;
        });
        control(&engine, "cancel_selection", &jobs, &entries, false);
        assert_eq!(rows(&settle(&engine)), ["error", "cancelled"]);
    }
}

#[test]
/// Un conflit attend sa réponse sans retenir ni ses voisins ni les lots suivants du même disque.
fn an_unanswered_conflict_does_not_hold_the_queue() {
    let f = Fixture::local();
    for name in ["a", "b", "c", "d"] {
        fs::write(f.0.join(name), name).unwrap();
    }
    for name in ["a", "c"] {
        fs::write(f.0.join("dest").join(name), b"old").unwrap();
    }
    let engine = Engine::new();
    enqueue(
        &engine,
        &["a", "b", "c"].map(|name| f.0.join(name)),
        f.0.join("dest"),
        "copy",
    );
    enqueue(&engine, &[f.0.join("d")], f.0.join("dest"), "copy");
    let state = wait(&engine, |s| {
        s["jobs"][0]["state"] == "conflict" && s["jobs"][1]["state"] == "done"
    });
    assert_eq!(rows(&state), ["conflict", "done", "conflict"]);
    assert_eq!(state["diagnostics"]["1"]["queue_reason"], "conflict");
    assert!(settle(&engine)["jobs"][0]["state"] == "conflict");
    assert!(engine.request(r#"{"command":"shutdown"}"#).is_err());
    // Chaque réponse vaut pour sa seule ligne, dans n’importe quel ordre.
    resolve(&engine, 1, 2, "skip", false);
    let state = wait(&engine, |s| {
        s["jobs"][0]["state"] == "conflict" && s["jobs"][0]["entries"][2]["state"] == "skipped"
    });
    assert_eq!(rows(&state), ["conflict", "done", "skipped"]);
    resolve(&engine, 1, 0, "replace", false);
    assert_eq!(rows(&finished(&engine)), ["done", "done", "skipped"]);
    assert_eq!(fs::read(f.0.join("dest/a")).unwrap(), b"a");
    assert_eq!(fs::read(f.0.join("dest/c")).unwrap(), b"old");
    engine.request(r#"{"command":"shutdown"}"#).unwrap();
}

#[test]
/// « Appliquer aux autres conflits » répond aussi à ceux qui sont déjà affichés.
fn one_answer_can_settle_every_pending_conflict() {
    let f = Fixture::local();
    let names = (0..40).map(|n| format!("f{n:02}")).collect::<Vec<_>>();
    for name in &names {
        fs::write(f.0.join(name), name).unwrap();
        fs::write(f.0.join("dest").join(name), b"old").unwrap();
    }
    let engine = Engine::new();
    let sources = names.iter().map(|name| f.0.join(name)).collect::<Vec<_>>();
    enqueue(&engine, &sources, f.0.join("dest"), "move");
    wait(&engine, |s| s["jobs"][0]["state"] == "conflict");
    resolve(&engine, 1, 7, "replace", true);
    assert_eq!(finished(&engine)["jobs"][0]["state"], "done");
    for name in &names {
        assert_eq!(
            fs::read(f.0.join("dest").join(name)).unwrap(),
            name.as_bytes()
        );
        assert!(!f.0.join(name).exists());
    }
}

#[test]
/// Annuler, masquer ou restaurer reste immédiat tant qu’un conflit attend.
fn commands_stay_available_during_a_conflict() {
    for command in ["cancel_selection", "delete_selection", "undo_selection"] {
        for whole in [true, false] {
            let f = Fixture::local();
            for name in ["a", "b"] {
                fs::write(f.0.join(name), name).unwrap();
            }
            fs::write(f.0.join("dest/b"), b"old").unwrap();
            let engine = Engine::new();
            enqueue(
                &engine,
                &["a", "b"].map(|name| f.0.join(name)),
                f.0.join("dest"),
                "copy",
            );
            wait(&engine, |s| s["jobs"][0]["state"] == "conflict");
            let (jobs, entries) = if whole {
                (vec![1], vec![])
            } else {
                (vec![], vec![(1, 1)])
            };
            control(&engine, command, &jobs, &entries, false);
            wait(&engine, |s| {
                s["jobs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|job| terminal(job["state"].as_str().unwrap()))
            });
            settle(&engine);
            assert_eq!(fs::read(f.0.join("dest/b")).unwrap(), b"old");
            assert_eq!(
                f.0.join("dest/a").exists(),
                !(whole && command == "undo_selection"),
                "{command} {whole}"
            );
            engine.request(r#"{"command":"shutdown"}"#).unwrap();
        }
    }
}

#[test]
/// Deux sources du même nom gardent leur ordre : la seconde attend la réponse donnée à la première.
fn a_conflict_holds_only_the_later_files_of_the_same_name() {
    let f = Fixture::local();
    for folder in ["one", "two"] {
        fs::create_dir(f.0.join(folder)).unwrap();
        fs::write(f.0.join(folder).join("same"), folder).unwrap();
    }
    fs::write(f.0.join("free"), b"free").unwrap();
    fs::write(f.0.join("dest/same"), b"old").unwrap();
    let engine = Engine::new();
    enqueue(
        &engine,
        &["one/same", "two/same", "free"].map(|name| f.0.join(name)),
        f.0.join("dest"),
        "copy",
    );
    let state = wait(&engine, |s| s["jobs"][0]["state"] == "conflict");
    assert_eq!(rows(&state), ["conflict", "waiting", "done"]);
    resolve(&engine, 1, 0, "replace", false);
    let state = wait(&engine, |s| {
        s["jobs"][0]["state"] == "conflict" && s["jobs"][0]["entries"][1]["state"] == "conflict"
    });
    assert_eq!(rows(&state), ["done", "conflict", "done"]);
    resolve(&engine, 1, 1, "replace", false);
    finished(&engine);
    assert_eq!(fs::read(f.0.join("dest/same")).unwrap(), b"two");
    settle(&engine);
    control(&engine, "undo_selection", &[1], &[], false);
    wait(&engine, |s| s["jobs"][0]["state"] == "undone");
    assert_eq!(fs::read(f.0.join("dest/same")).unwrap(), b"old");
}

#[test]
/// Un déplacement ajouté ensuite n’emporte pas la source d’un fichier dont le conflit attend.
fn a_later_move_waits_for_the_conflict_on_its_files() {
    let f = Fixture::local();
    fs::create_dir(f.0.join("away")).unwrap();
    fs::create_dir(f.0.join("dest/source")).unwrap();
    fs::create_dir(f.0.join("dest/source/sub")).unwrap();
    fs::write(f.0.join("dest/source/sub/été\n.txt"), b"old").unwrap();
    let engine = Engine::new();
    enqueue(&engine, &[f.0.join("source")], f.0.join("dest"), "copy");
    wait(&engine, |s| s["jobs"][0]["state"] == "conflict");
    enqueue(&engine, &[f.0.join("source")], f.0.join("away"), "move");
    wait(&engine, |s| s["jobs"][1]["state"] == "waiting");
    let state = settle(&engine);
    assert_eq!(state["jobs"][1]["state"], "waiting");
    assert_eq!(state["diagnostics"]["2"]["blockers"], json!([1]));
    let index = rows(&state)
        .iter()
        .position(|row| row == "conflict")
        .unwrap();
    resolve(&engine, 1, index, "replace", false);
    wait(&engine, |s| s["jobs"][1]["state"] == "done");
    assert_eq!(
        fs::read(f.0.join("dest/source/sub/été\n.txt")).unwrap(),
        b"bonjour\0monde"
    );
    assert!(f.0.join("away/source/sub/été\n.txt").exists() && !f.0.join("source").exists());
}

#[test]
/// Une réponse survit à une pause ; « ignorer » vaut encore si le fichier gênant a disparu.
fn an_answer_given_while_paused_is_kept() {
    let f = Fixture::local();
    fs::write(f.0.join("a"), b"new").unwrap();
    fs::write(f.0.join("dest/a"), b"old").unwrap();
    let engine = Engine::new();
    enqueue(&engine, &[f.0.join("a")], f.0.join("dest"), "copy");
    wait(&engine, |s| s["jobs"][0]["state"] == "conflict");
    pause_queue(&engine, true);
    resolve(&engine, 1, 0, "skip", false);
    fs::remove_file(f.0.join("dest/a")).unwrap();
    pause_queue(&engine, false);
    assert_eq!(rows(&finished(&engine)), ["skipped"]);
    assert!(!f.0.join("dest/a").exists());
}

#[test]
/// Fermer brutalement pendant un conflit permet de reprendre, puis de reposer la question.
fn a_pending_conflict_survives_a_restart() {
    let f = Fixture::local();
    for name in ["a", "b"] {
        fs::write(f.0.join(name), name).unwrap();
    }
    fs::write(f.0.join("dest/a"), b"old").unwrap();
    let journal = f.0.join("journal/state.json");
    let engine = Engine::persistent(journal.clone()).unwrap();
    engine
        .request(r#"{"command":"configure","resume_interrupted":true}"#)
        .unwrap();
    enqueue(
        &engine,
        &["a", "b"].map(|name| f.0.join(name)),
        f.0.join("dest"),
        "copy",
    );
    wait(&engine, |s| s["jobs"][0]["state"] == "conflict");
    engine.save().unwrap();
    let copy = f.0.join("restart");
    fs::create_dir(&copy).unwrap();
    for entry in fs::read_dir(journal.parent().unwrap()).unwrap() {
        let path = entry.unwrap().path();
        fs::copy(&path, copy.join(path.file_name().unwrap())).unwrap();
    }
    engine.request(r#"{"command":"cancel_all"}"#).unwrap();
    let engine = Engine::persistent(copy.join("state.json")).unwrap();
    let state = wait(&engine, |s| s["jobs"][0]["state"] == "conflict");
    assert_eq!(rows(&state), ["conflict", "done"]);
    resolve(&engine, 1, 0, "replace", false);
    assert_eq!(finished(&engine)["jobs"][0]["state"], "done");
    assert_eq!(fs::read(f.0.join("dest/a")).unwrap(), b"a");
}

fn mkfifo(path: &Path) {
    assert!(std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .unwrap()
        .success());
}

#[test]
/// Un élément spécial ou illisible reste en erreur sur sa ligne ; tout le reste est transféré.
fn an_unreadable_item_does_not_reject_the_batch() {
    for mode in ["copy", "move"] {
        let f = Fixture::local();
        mkfifo(&f.0.join("source/pipe"));
        let closed = f.0.join("source/closed");
        fs::create_dir(&closed).unwrap();
        fs::write(closed.join("inside"), b"inside").unwrap();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&closed).is_ok() {
            return; // Rien n’est illisible pour l’administrateur d’un conteneur.
        }
        let engine = Engine::new();
        enqueue(&engine, &[f.0.join("source")], f.0.join("dest"), mode);
        let state = finished(&engine);
        assert_eq!(state["jobs"][0]["state"], "error");
        let failed = state["jobs"][0]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["kind"] == "unscanned")
            .collect::<Vec<_>>();
        assert_eq!(failed.len(), 2, "{state}");
        assert!(failed.iter().all(|entry| entry["state"] == "error"
            && entry["error"]
                .as_str()
                .unwrap()
                .contains(f.0.to_str().unwrap())));
        assert!(f.0.join("dest/source/sub/été\n.txt").exists());
        assert!(!f.0.join("dest/source/closed").exists());
        assert!(f.0.join("source/pipe").exists());
        settle(&engine);
        // Une fois le dossier lisible, réessayer copie aussi son contenu ; le tube reste refusé.
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
        control(&engine, "retry_errors", &[1], &[], false);
        wait(&engine, |s| s["jobs"][0]["state"] == "error");
        settle(&engine);
        assert_eq!(
            fs::read(f.0.join("dest/source/closed/inside")).unwrap(),
            b"inside"
        );
        // Le tube retiré, rien n’empêche plus de terminer.
        fs::remove_file(f.0.join("source/pipe")).unwrap();
        fs::write(f.0.join("source/pipe"), b"now a file").unwrap();
        control(&engine, "retry_errors", &[1], &[], false);
        let state = wait(&engine, |s| s["jobs"][0]["state"] == "done");
        assert_eq!(
            fs::read(f.0.join("dest/source/pipe")).unwrap(),
            b"now a file"
        );
        assert_eq!(f.0.join("source").exists(), mode == "copy", "{state}");
        control(&engine, "undo_selection", &[1], &[], false);
        wait(&engine, |s| s["jobs"][0]["state"] == "undone");
        assert!(closed.join("inside").exists() && !f.0.join("dest/source").exists());
    }
}

#[test]
/// Les trous d’une image disque ne réclament pas de place ; ses données, si.
fn sparse_files_only_need_the_space_of_their_data() {
    use std::os::unix::fs::FileExt;
    let f = Fixture::local();
    let image = f.0.join("image");
    let file = fs::File::create(&image).unwrap();
    let free = space::volume(&f.0.join("dest/file")).unwrap().available;
    file.set_len(free + (4 << 30)).unwrap();
    file.write_all_at(&[1; 100_000], 0).unwrap();
    file.write_all_at(&[2; 10], 70 << 20).unwrap();
    let engine = Engine::new();
    engine
        .request(r#"{"command":"configure","verify_space":true}"#)
        .unwrap();
    pause_queue(&engine, true);
    enqueue(&engine, &[image], f.0.join("dest"), "copy");
    wait(&engine, |s| s["jobs"][0]["state"] == "waiting");
    engine.check_queue_space(1).unwrap();
    let id = engine.request(r#"{"command":"simulation_begin"}"#).unwrap()["id"].clone();
    let plan = engine
        .request(
            &json!({"command":"simulate","id":id,"sources":[f.0.join("image")],"destination":f.0.join("source")})
                .to_string(),
        )
        .unwrap();
    let required = plan["volumes"][0]["required"].as_u64().unwrap();
    assert!((100_010..=4 * 65536).contains(&required), "{required}");
}

#[test]
/// Étiquettes et dates de dossiers suivent la copie, le déplacement par copie et son retour.
fn tags_and_folder_dates_are_preserved() {
    let date = std::time::SystemTime::UNIX_EPOCH + Duration::new(978_307_200, 123_000_000);
    let set_date = |path: &Path| {
        fs::File::open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(date))
            .unwrap();
    };
    let tagged = |path: &Path| {
        let name = std::ffi::CString::new("user.xdg.tags").unwrap();
        let path = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        unsafe extern "C" {
            fn lgetxattr(
                path: *const std::ffi::c_char,
                name: *const std::ffi::c_char,
                value: *mut u8,
                size: usize,
            ) -> isize;
        }
        let mut value = [0u8; 16];
        // SAFETY : chaînes et tampon valides pendant l’appel.
        let count = unsafe {
            lgetxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr(),
                value.len(),
            )
        };
        count == 5 && value[..5] == *b"photo"
    };
    // Un dossier fusionné ne rapporte pas à la source les étiquettes du dossier qui l’a reçu.
    {
        let f = Fixture::local();
        fs::create_dir(f.0.join("dest/source")).unwrap();
        set_test_attribute(&f.0.join("dest/source"), "user.xdg.tags", b"photo");
        let engine = Engine::new();
        enqueue(&engine, &[f.0.join("source")], f.0.join("dest"), "move");
        wait(&engine, |s| s["jobs"][0]["state"] == "done");
        settle(&engine);
        assert!(!f.0.join("source").exists());
        control(&engine, "undo_selection", &[1], &[], false);
        wait(&engine, |s| s["jobs"][0]["state"] == "undone");
        assert!(f.0.join("source").exists());
        assert!(!tagged(&f.0.join("source")));
        assert!(tagged(&f.0.join("dest/source")));
    }
    for mode in ["copy", "move"] {
        let f = Fixture::local();
        let file = "source/sub/été\n.txt";
        // Un fichier en lecture seule garde aussi ses étiquettes.
        for path in ["source", "source/sub", file] {
            set_test_attribute(&f.0.join(path), "user.xdg.tags", b"photo");
        }
        fs::set_permissions(f.0.join(file), fs::Permissions::from_mode(0o444)).unwrap();
        set_date(&f.0.join("source/sub"));
        set_date(&f.0.join("source"));
        let engine = Engine::new();
        // Le contrôle MD5 impose une vraie copie au déplacement.
        engine
            .request(r#"{"command":"configure","verify_md5":true}"#)
            .unwrap();
        enqueue(&engine, &[f.0.join("source")], f.0.join("dest"), mode);
        wait(&engine, |s| s["jobs"][0]["state"] == "done");
        settle(&engine);
        let check = |root: &Path| {
            for path in ["source", "source/sub", file] {
                assert!(tagged(&root.join(path)), "{mode} {path}");
            }
            for path in ["source", "source/sub"] {
                let modified = fs::metadata(root.join(path)).unwrap().modified().unwrap();
                assert_eq!(modified, date, "{mode} {root:?} {path}");
            }
        };
        check(&f.0.join("dest"));
        assert_eq!(f.0.join("source").exists(), mode == "copy");
        control(&engine, "undo_selection", &[1], &[], false);
        wait(&engine, |s| s["jobs"][0]["state"] == "undone");
        settle(&engine);
        check(&f.0);
        assert!(!f.0.join("dest/source").exists());
    }
}
#[test]
/// Une réponse arrivée pendant que le travailleur met le lot de côté ne doit pas être oubliée.
fn an_answer_racing_with_the_parked_batch_is_never_lost() {
    let f = Fixture::local();
    let names = ["a", "b", "c"];
    for name in names {
        fs::write(f.0.join(name), format!("new-{name}")).unwrap();
        fs::write(f.0.join("dest").join(name), format!("old-{name}")).unwrap();
    }
    let sources = names.map(|name| f.0.join(name));
    let engine = Engine::new();
    for id in 1..=100u64 {
        engine
            .request(
                &json!({"command":"enqueue","sources":sources,"destination":f.0.join("dest")})
                    .to_string(),
            )
            .unwrap();
        let clock = std::time::Instant::now();
        // Sans attente entre deux lectures : la réponse part dès que le conflit est visible.
        loop {
            let state = engine.shared.state.lock().unwrap();
            let job = state.jobs.iter().find(|job| job.id == id).unwrap();
            if job.state == TransferState::Done {
                break;
            }
            let row = job
                .entries
                .iter()
                .position(|entry| entry.state == TransferState::Conflict);
            assert!(
                clock.elapsed() < Duration::from_secs(5),
                "{id}: {:?} {:?}",
                job.state,
                job.entries.iter().map(|e| &e.state).collect::<Vec<_>>()
            );
            drop(state);
            if let Some(row) = row {
                engine
                    .request(
                        &json!({"command":"resolve","id":id,"index":row,"action":"skip"})
                            .to_string(),
                    )
                    .unwrap();
            }
            std::hint::spin_loop();
        }
    }
}

/// Trois fichiers en attente au moment d’un arrêt brutal ; `change` agit avant la relance.
fn crashed_batch(change: impl FnOnce(&Fixture)) -> (Fixture, Engine) {
    let f = Fixture::local();
    let names = ["a", "b", "c"].map(|name| f.0.join(name));
    for name in &names {
        fs::write(name, b"data").unwrap();
    }
    let journal = f.0.join("journal/state.json");
    let first = Engine::persistent(journal.clone()).unwrap();
    first
        .request(r#"{"command":"configure","resume_interrupted":true}"#)
        .unwrap();
    pause_queue(&first, true);
    enqueue(&first, &names, f.0.join("dest"), "copy");
    wait(&first, |s| s["jobs"][0]["state"] == "waiting");
    // La fermeture attend la fin de la préparation, donc son enregistrement.
    let crashed = f.0.join("crashed/state.json");
    fs::create_dir(f.0.join("crashed")).unwrap();
    wait(&first, |_| {
        for extension in ["json", "json.wal"] {
            fs::copy(
                journal.with_extension(extension),
                crashed.with_extension(extension),
            )
            .unwrap();
        }
        journal::load(&crashed).is_ok_and(|(state, _)| state.jobs[0].entries.len() == 3)
    });
    first.request(r#"{"command":"cancel_all"}"#).unwrap();
    change(&f);
    let engine = Engine::persistent(crashed).unwrap();
    pause_queue(&engine, false);
    (f, engine)
}

#[test]
/// Une source disparue ou remplacée ne retient pas les autres fichiers d’un lot interrompu.
fn a_missing_source_only_fails_its_row_on_resume() {
    for replaced in [false, true] {
        let (f, engine) = crashed_batch(|f| {
            fs::rename(f.0.join("b"), f.0.join("old")).unwrap();
            if replaced {
                fs::write(f.0.join("b"), b"other").unwrap();
            }
        });
        let state = wait(&engine, |s| {
            s["jobs"][0]["state"] == "error" && s["jobs"][0]["entries"][2]["state"] == "done"
        });
        assert_eq!(rows(&state), ["done", "error", "done"]);
        assert_eq!(state["jobs"][0]["error"], "");
        assert!(!f.0.join("dest/b").exists());
        // Le fichier revenu, sa seule ligne repart.
        if !replaced {
            fs::rename(f.0.join("old"), f.0.join("b")).unwrap();
        }
        engine
            .request(r#"{"command":"retry_errors","jobs":[1],"entries":[]}"#)
            .unwrap();
        let state = wait(&engine, |s| s["jobs"][0]["state"] == "done");
        assert_eq!(rows(&state), ["done", "done", "done"]);
    }
}

#[test]
/// Un lot dont toutes les sources ont disparu se termine en erreur, sans rester bloqué.
fn a_resume_without_any_source_ends() {
    let (_f, engine) = crashed_batch(|f| {
        for name in ["a", "b", "c"] {
            fs::remove_file(f.0.join(name)).unwrap();
        }
    });
    let state = wait(&engine, |s| s["jobs"][0]["state"] == "error");
    assert_eq!(rows(&state), ["error", "error", "error"]);
    engine.request(r#"{"command":"shutdown"}"#).unwrap();
}

#[test]
/// Une source disparue ne retient ni les autres erreurs relancées ni les lignes déjà terminées.
fn a_missing_source_only_fails_its_row_on_retry() {
    let f = Fixture::local();
    let names = ["a", "b", "c", "ok"].map(|name| f.0.join(name));
    for name in &names {
        fs::write(name, b"data").unwrap();
    }
    for name in &names[..3] {
        fs::set_permissions(name, fs::Permissions::from_mode(0o000)).unwrap();
    }
    if fs::File::open(&names[0]).is_ok() {
        return; // Rien n’est illisible pour l’administrateur d’un conteneur.
    }
    let engine = Engine::new();
    enqueue(&engine, &names, f.0.join("dest"), "copy");
    wait(&engine, |s| s["jobs"][0]["state"] == "error");
    fs::remove_file(&names[1]).unwrap();
    // Un type différent est lui aussi signalé sur sa seule ligne.
    fs::remove_file(&names[2]).unwrap();
    fs::create_dir(&names[2]).unwrap();
    fs::set_permissions(&names[0], fs::Permissions::from_mode(0o644)).unwrap();
    let retry = r#"{"command":"retry_errors","jobs":[1],"entries":[]}"#;
    engine.request(retry).unwrap();
    let state = wait(&engine, |s| {
        s["jobs"][0]["state"] == "error" && s["jobs"][0]["entries"][0]["state"] == "done"
    });
    assert_eq!(rows(&state), ["done", "error", "error", "done"]);
    let entries = &state["jobs"][0]["entries"];
    assert!(entries[1]["error"]
        .as_str()
        .unwrap()
        .contains("Cannot retry"));
    assert!(entries[2]["error"]
        .as_str()
        .unwrap()
        .contains("type changed"));
    // Relancer un lot où plus rien n’est possible se termine aussi.
    engine.request(retry).unwrap();
    let state = finished_error(&engine);
    assert_eq!(rows(&state), ["done", "error", "error", "done"]);
}
fn finished_error(engine: &Engine) -> Value {
    wait(engine, |s| {
        s["jobs"][0]["state"] == "error" && s["jobs"][0]["undo_requested"] != true
    })
}

#[test]
/// Réactiver un lot annulé dont une source manque copie les autres et signale celle-ci.
fn reactivating_a_batch_reports_its_missing_source() {
    let f = Fixture::local();
    let names = ["a", "b"].map(|name| f.0.join(name));
    for name in &names {
        fs::write(name, b"data").unwrap();
    }
    let engine = Engine::new();
    pause_queue(&engine, true);
    enqueue(&engine, &names, f.0.join("dest"), "copy");
    wait(&engine, |s| s["jobs"][0]["state"] == "waiting");
    engine.request(r#"{"command":"cancel_all"}"#).unwrap();
    wait(&engine, |s| s["jobs"][0]["state"] == "cancelled");
    fs::remove_file(&names[1]).unwrap();
    pause_queue(&engine, false);
    control(&engine, "retry_selection", &[1], &[], false);
    let state = wait(&engine, |s| s["jobs"][0]["state"] == "error");
    assert_eq!(rows(&state), ["done", "error"]);
}

#[test]
/// Un fichier supprimé pendant le débranchement ne retient pas les autres après le retour du volume.
fn a_file_removed_offline_only_fails_its_row() {
    let f = Fixture::local();
    let source = f.0.join("usb");
    fs::create_dir(&source).unwrap();
    for name in ["a", "b", "c"] {
        fs::write(source.join(name), b"data").unwrap();
    }
    let engine = Engine::new();
    pause_queue(&engine, true);
    enqueue(
        &engine,
        &["a", "b", "c"].map(|name| source.join(name)),
        f.0.join("dest"),
        "copy",
    );
    wait(&engine, |s| s["jobs"][0]["state"] == "waiting");
    reconnect_guard(&engine, 1, source.clone());
    fs::rename(&source, f.0.join("offline")).unwrap();
    pause_queue(&engine, false);
    wait(&engine, |s| s["jobs"][0]["state"] == "device_waiting");
    fs::remove_file(f.0.join("offline/b")).unwrap();
    fs::rename(f.0.join("offline"), &source).unwrap();
    let state = wait(&engine, |s| s["jobs"][0]["state"] == "error");
    assert_eq!(rows(&state), ["done", "error", "done"]);
}

#[test]
/// Un dossier entièrement déplacé quitte la source même si un autre fichier du lot échoue.
fn a_failed_file_does_not_keep_other_moved_folders() {
    let f = Fixture::local();
    for path in ["x/bad", "x/sub/good", "y/good"] {
        let path = f.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"1").unwrap();
    }
    let bad = f.0.join("x/bad");
    fs::set_permissions(&bad, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&bad).is_ok() {
        return; // Rien n’est illisible pour l’administrateur d’un conteneur.
    }
    let engine = Engine::new();
    engine
        .request(r#"{"command":"configure","verify_md5":true}"#)
        .unwrap();
    enqueue(
        &engine,
        &["x", "y"].map(|n| f.0.join(n)),
        f.0.join("dest"),
        "move",
    );
    wait(&engine, |s| s["jobs"][0]["state"] == "error");
    assert!(bad.exists() && !f.0.join("x/sub").exists() && !f.0.join("y").exists());
    // La relance recrée puis termine ce qu’il faut, et la remise en état rend tout.
    fs::set_permissions(&bad, fs::Permissions::from_mode(0o644)).unwrap();
    engine
        .request(r#"{"command":"retry_errors","jobs":[1],"entries":[]}"#)
        .unwrap();
    wait(&engine, |s| s["jobs"][0]["state"] == "done");
    assert!(!f.0.join("x").exists() && f.0.join("dest/x/sub/good").exists());
    control(&engine, "undo_selection", &[1], &[], false);
    wait(&engine, |s| s["jobs"][0]["state"] == "undone");
    for path in ["x/bad", "x/sub/good", "y/good"] {
        assert_eq!(fs::read(f.0.join(path)).unwrap(), b"1");
    }
    assert_eq!(fs::read_dir(f.0.join("dest")).unwrap().count(), 0);
}

#[test]
/// La simulation signale un nom non UTF-8 sur sa ligne, comme la copie, sans perdre les autres.
fn simulation_reports_a_name_that_is_not_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let f = Fixture::local();
    let folder = f.0.join("folder");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("good"), b"1").unwrap();
    fs::write(folder.join(std::ffi::OsStr::from_bytes(b"bad\xff")), b"1").unwrap();
    let engine = Engine::new();
    let id = engine.request(r#"{"command":"simulation_begin"}"#).unwrap()["id"].clone();
    let plan = engine
        .request(
            &json!({"command":"simulate","id":id,"sources":[folder],
            "destination":f.0.join("dest"),"mode":"copy"})
            .to_string(),
        )
        .unwrap();
    let actions = plan["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["action"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(actions, ["copy", "error", "copy"]);
}

#[test]
/// Un gros lot ne fait refuser que lui-même, et compte encore pour ceux qui le suivent.
fn space_is_checked_in_queue_order() {
    let f = Fixture::local();
    for name in ["small", "huge", "last"] {
        fs::write(f.0.join(name), b"1").unwrap();
    }
    let engine = Engine::new();
    engine
        .request(r#"{"command":"configure","verify_space":true}"#)
        .unwrap();
    pause_queue(&engine, true);
    for name in ["small", "huge", "last"] {
        enqueue(&engine, &[f.0.join(name)], f.0.join("dest"), "copy");
    }
    wait(&engine, |s| {
        s["jobs"][2]["state"] == "waiting" && s["jobs"][1]["state"] == "waiting"
    });
    engine.update(2, |job| job.entries[0].size = 1 << 60);
    // En pause, aucun lot n’écrira avant un nouveau contrôle.
    assert!(engine.check_queue_space(3).is_ok());
    engine.shared.state.lock().unwrap().paused = false;
    assert!(engine.check_queue_space(1).is_ok());
    assert!(engine.check_queue_space(2).is_err());
    assert!(engine.check_queue_space(3).is_err());
    engine
        .request(r#"{"command":"reorder_queue","ids":[3],"action":"next"}"#)
        .unwrap();
    assert!(engine.check_queue_space(3).is_ok());
    engine
        .request(r#"{"command":"pause","paused":false}"#)
        .unwrap();
    let state = wait(&engine, |s| {
        s["jobs"][1]["state"] == "error" && s["jobs"][2]["state"] == "done"
    });
    assert_eq!(state["jobs"][0]["state"], "done");
}

#[test]
/// Un manque de place pour la ligne reprise seule laisse ses voisines en pause, prêtes à partir.
fn a_space_refusal_keeps_the_paused_rows() {
    let f = Fixture::local();
    let folder = f.0.join("folder");
    fs::create_dir(&folder).unwrap();
    for name in ["a", "b"] {
        fs::write(folder.join(name), b"1").unwrap();
    }
    let engine = Engine::new();
    engine
        .request(r#"{"command":"configure","verify_space":true}"#)
        .unwrap();
    pause_queue(&engine, true);
    enqueue(&engine, &[folder], f.0.join("dest"), "copy");
    let state = wait(&engine, |s| s["jobs"][0]["state"] == "waiting");
    let rows = state["jobs"][0]["entries"].as_array().unwrap();
    let row = |name: &str| {
        rows.iter()
            .position(|row| row["source"].as_str().unwrap().ends_with(name))
            .unwrap()
    };
    let (huge, other) = (row("/a"), row("/b"));
    engine.update(1, |job| job.entries[huge].size = 1 << 60);
    engine
        .request(
            &json!({"command":"pause_selection","jobs":[],"paused":false,
            "entries":[{"job":1,"index":huge}]})
            .to_string(),
        )
        .unwrap();
    let state = wait(&engine, |s| {
        s["jobs"][0]["entries"][huge]["state"] == "error"
    });
    let error = state["jobs"][0]["entries"][huge]["error"].as_str().unwrap();
    assert!(error.contains("Not enough space"), "{error}");
    assert_eq!(state["jobs"][0]["entries"][other]["state"], "waiting");
    assert_eq!(state["jobs"][0]["error"], "");
    pause_queue(&engine, false);
    let state = wait(&engine, |s| s["jobs"][0]["state"] == "error");
    assert_eq!(state["jobs"][0]["entries"][other]["state"], "done");
    assert_eq!(fs::read(f.0.join("dest/folder/b")).unwrap(), b"1");
    assert!(!f.0.join("dest/folder/a").exists());
}

#[test]
/// Un réglage refusé faute d’enregistrement n’est pas appliqué en secret : l’interface affiche l’ancien.
fn a_setting_that_cannot_be_saved_is_not_applied() {
    let f = Fixture::local();
    let engine = Engine::persistent(f.0.join("journal/state.json")).unwrap();
    engine
        .request(r#"{"command":"configure","verify_md5":true,"rate_limit":5000}"#)
        .unwrap();
    fs::rename(f.0.join("journal"), f.0.join("moved")).unwrap();
    fs::write(f.0.join("journal"), b"").unwrap();
    engine
        .request(
            r#"{"command":"configure","verify_md5":false,"verify_space":true,"rate_limit":9000,
            "conflict_policy":"rename","exclusions":{"include_hidden":false}}"#,
        )
        .unwrap_err();
    {
        let state = engine.shared.state.lock().unwrap();
        assert!(state.verify_md5 && !state.verify_space);
        assert_eq!(state.rate_limit, 5000);
        assert_eq!(state.conflict_policy, "ask");
        assert!(state.exclusions.include_hidden);
    }
    // Au démarrage, la fenêtre transmet des choix déjà affichés : ils s’appliquent quand même.
    engine
        .request(r#"{"command":"configure","startup":true,"verify_md5":false}"#)
        .unwrap_err();
    assert!(!engine.shared.state.lock().unwrap().verify_md5);
    fs::remove_file(f.0.join("journal")).unwrap();
    fs::rename(f.0.join("moved"), f.0.join("journal")).unwrap();
    engine
        .request(r#"{"command":"configure","verify_space":true}"#)
        .unwrap();
}
