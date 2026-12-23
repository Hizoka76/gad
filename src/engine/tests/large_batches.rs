//! Gros lots : le coût d’un fichier copié ne doit pas dépendre du nombre de lignes du lot.
use super::*;

/// Lot synthétique dont chaque ligne terminée porte un journal de taille réaliste.
fn finished_batch(count: usize) -> Job {
    let stamp = undo::Stamp::read(Path::new("/")).unwrap();
    let entries = (0..count)
        .map(|index| {
            let record = undo::Record {
                source_stamp: Some(stamp.clone()),
                staging_stamp: Some(stamp.clone()),
                result: Some(stamp.clone()),
                staging: Some(format!("/destination/dossier/document-{index:06}.txt.part").into()),
                digest: Some("0".repeat(32)),
                ..Default::default()
            };
            json!({"source":format!("/source/dossier/document-{index:06}.txt"),"destination":format!("/destination/dossier/document-{index:06}.txt"),"kind":"file","size":5,"copied":5,"verified":0,"state":"done","error":"","undo":record})
        })
        .collect::<Vec<_>>();
    serde_json::from_value(json!({"id":1,"sources":["/source/dossier"],"destination":"/destination","mode":"copy","verify_md5":false,"state":"running","error":"","cancel":false,"policy":"ask","journaled":true,"entries":entries})).unwrap()
}
fn state_json(state: &State) -> Value {
    serde_json::to_value(state).unwrap()
}

#[test]
/// Au-delà de 8 Mio, chaque étape réécrivait le lot entier : le disque et la fenêtre se figeaient.
fn one_changed_row_writes_a_bounded_record_in_a_huge_batch() {
    let fixture = Fixture::local();
    let path = fixture.0.join("journal/state.json");
    let mut state = State {
        jobs: vec![finished_batch(12_000).into()],
        ..State::default()
    };
    let mut writer = journal::Writer::default();
    writer.save(&path, &state, false).unwrap();
    let snapshot = fs::metadata(&path).unwrap();
    assert!(snapshot.len() > 8 * 1024 * 1024, "{}", snapshot.len());
    for index in 0..200 {
        state.jobs[0].entry_mut(index).unwrap().error = format!("étape {index}");
        state.jobs[0].set_execution_order(index as u64);
        writer.save(&path, &state, false).unwrap();
    }
    let log = fs::metadata(journal::log_path(&path)).unwrap().len();
    assert!(log < 1024 * 1024, "{log}");
    // Un seul instantané : ses 8 Mio ne sont pas republiés tous les 64 enregistrements.
    assert_eq!(fs::metadata(&path).unwrap().ino(), snapshot.ino());
    let (loaded, sequence) = journal::load(&path).unwrap();
    assert_eq!(sequence, 200);
    assert_eq!(state_json(&loaded), state_json(&state));
}

#[test]
/// Lignes, lots complets et deltas de texte se succèdent sans jamais utiliser une base périmée.
fn row_records_mix_with_full_jobs_and_text_deltas() {
    let fixture = Fixture::local();
    let path = fixture.0.join("journal/state.json");
    let mut state = State {
        jobs: vec![finished_batch(20).into()],
        ..State::default()
    };
    let mut writer = journal::Writer::default();
    writer.save(&path, &state, false).unwrap();
    for step in 0..40usize {
        match step % 5 {
            0 | 1 => state.jobs[0].error = format!("lot {step}"),
            2 => state.jobs[0].entry_mut(step % 20).unwrap().error = format!("ligne {step}"),
            3 => state.jobs[0].set_state(if step % 2 == 0 {
                TransferState::Running
            } else {
                TransferState::Waiting
            }),
            _ => {
                state.jobs[0].set_counter(step % 20, snapshot::Counter::Copied, step as u64);
                state.jobs[0].set_rate(step as u64);
            }
        }
        writer.save(&path, &state, false).unwrap();
        assert_eq!(
            state_json(&journal::load(&path).unwrap().0),
            state_json(&state),
            "étape {step}"
        );
    }
}

#[test]
/// Une ligne hors du lot ou un lot inconnu refuse le chargement et conserve les fichiers du journal.
fn invalid_row_records_are_rejected_without_changing_the_journal() {
    let fixture = Fixture::local();
    let path = fixture.0.join("journal/state.json");
    let mut state = State {
        jobs: vec![finished_batch(2).into()],
        ..State::default()
    };
    let mut writer = journal::Writer::default();
    writer.save(&path, &state, false).unwrap();
    state.jobs[0].entry_mut(1).unwrap().error = "changée".into();
    writer.save(&path, &state, false).unwrap();
    let log = journal::log_path(&path);
    let line = fs::read(&log).unwrap();
    let original: Value = serde_json::from_slice(&line[33..]).unwrap();
    assert_eq!(original["format"], 3);
    for change in ["row", "job", "format", "repeated"] {
        let mut value = original.clone();
        match change {
            "row" => value["entry_patches"][0]["entries"][0][0] = json!(2),
            "job" => value["entry_patches"][0]["id"] = json!(9),
            "format" => value["format"] = json!(2),
            _ => {
                let patch = value["entry_patches"][0].clone();
                value["entry_patches"].as_array_mut().unwrap().push(patch);
            }
        }
        let payload = serde_json::to_string(&value).unwrap();
        let bytes = format!("{:x} {payload}\n", md5::compute(payload.as_bytes()));
        fs::write(&log, &bytes).unwrap();
        assert!(journal::load(&path).is_err(), "{change}");
        assert_eq!(fs::read(&log).unwrap(), bytes.as_bytes());
    }
}

#[test]
/// La fenêtre ne reçoit que les lignes modifiées ; un ancien client garde le lot complet.
fn row_updates_are_sent_only_to_clients_that_request_them() {
    let engine = Engine::unstarted(
        State {
            jobs: vec![finished_batch(300).into()],
            ..State::default()
        },
        None,
    );
    let since = engine.poll_changes(None, true, true).unwrap()["revision"].as_u64();
    engine.update_entry(1, 7, |entry| {
        entry.state = TransferState::Error;
        entry.error = "échec".into();
    });
    engine.update(1, |job| job.set_state(TransferState::Waiting));
    engine.progress(1, 8, snapshot::Counter::Copied, 3);
    let modern = engine.poll_changes(since, true, true).unwrap();
    assert!(modern["jobs"].as_array().unwrap().is_empty());
    let patch = &modern["job_patches"][0];
    assert_eq!(patch["state"], "waiting");
    let rows = patch["entries"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (&rows[0]["index"], &rows[0]["error"]),
        (&json!(7), &json!("échec"))
    );
    assert_eq!(
        rows[1],
        json!({"index":8,"copied":3,"verified":0,"resume_checked":0})
    );
    let old = engine.poll_changes(since, true, false).unwrap();
    assert_eq!(old["jobs"][0]["entries"].as_array().unwrap().len(), 300);
    assert!(old["job_patches"].as_array().unwrap().is_empty());
}

#[test]
/// Un disque lent pendant fsync ne doit plus retenir le verrou que prend la fenêtre.
fn journal_capture_releases_the_engine_before_writing() {
    let fixture = Fixture::local();
    let engine = Engine::persistent(fixture.0.join("journal/state.json")).unwrap();
    let mut writer = engine.shared.writer.lock().unwrap();
    engine.shared.state.lock().unwrap().rate_limit = 5;
    let path = engine.shared.history_path.clone().unwrap();
    let pending = {
        let state = engine.shared.state.lock().unwrap();
        writer.capture(&path, &state, false).unwrap().unwrap()
    };
    // L’état change entre la capture et son écriture : la sauvegarde suivante le reprend.
    engine.shared.state.lock().unwrap().rate_limit = 6;
    writer.commit(&path, pending, true).unwrap();
    assert_eq!(journal::load(&path).unwrap().0.rate_limit, 5);
    drop(writer);
    engine.save().unwrap();
    assert_eq!(journal::load(&path).unwrap().0.rate_limit, 6);
    engine.request(r#"{"command":"shutdown"}"#).unwrap();
}

#[test]
/// Un enregistrement différé est lisible aussitôt, puis rendu durable même sans autre changement.
fn deferred_records_are_synced_by_the_next_durable_save() {
    let fixture = Fixture::local();
    let path = fixture.0.join("journal/state.json");
    let engine = Engine::persistent(path.clone()).unwrap();
    engine.shared.state.lock().unwrap().rate_limit = 7;
    engine.save_deferred().unwrap();
    assert_eq!(journal::load(&path).unwrap().0.rate_limit, 7);
    assert!(engine.shared.writer.lock().unwrap().unsynced());
    engine.save().unwrap();
    assert!(!engine.shared.writer.lock().unwrap().unsynced());
    engine.request(r#"{"command":"shutdown"}"#).unwrap();
}

#[test]
#[ignore = "benchmark explicite : beaucoup de petits fichiers, journal durable et interrogation concurrente"]
/// Mesure la copie et l’attente d’un client qui interroge le moteur comme la fenêtre Qt.
/// GAD_BENCH_DIR choisit un disque réel ; GAD_BENCH_FILES le nombre de fichiers.
fn benchmark_many_small_files() {
    let root = std::env::var_os("GAD_BENCH_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let count = std::env::var("GAD_BENCH_FILES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(5000usize);
    // GAD_BENCH_FLAT : chaque fichier est une source sélectionnée, au lieu d’un seul dossier.
    let flat = std::env::var_os("GAD_BENCH_FLAT").is_some();
    let fixture = Fixture::new_in(&root);
    let mut sources = Vec::new();
    for index in 0..count {
        let folder = fixture.0.join(format!("source/folder-{:03}", index / 50));
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join(format!("document-{index:06}.txt"));
        fs::write(&file, b"petit").unwrap();
        sources.push(file);
    }
    if !flat {
        sources = vec![fixture.0.join("source")];
    }
    let written = || {
        fs::read_to_string("/proc/self/io")
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("wchar: ").map(str::to_owned))
            .unwrap()
            .parse::<u64>()
            .unwrap()
    };
    let engine = Engine::persistent(fixture.0.join("state/state.json")).unwrap();
    let before = written();
    let start = std::time::Instant::now();
    engine
        .request(
            &json!({"command":"enqueue","sources":sources,"destination":fixture.0.join("dest")})
                .to_string(),
        )
        .unwrap();
    let mut since = Value::Null;
    let (mut polls, mut total, mut worst) = (0u32, Duration::ZERO, Duration::ZERO);
    let mut waits = Vec::new();
    let mut finished = false;
    while !finished && start.elapsed() < Duration::from_secs(40) {
        thread::sleep(Duration::from_millis(150));
        let clock = std::time::Instant::now();
        let request =
            json!({"command":"poll","since":since,"entry_deltas":true,"entry_updates":true})
                .to_string();
        let result = engine.request(&request).unwrap();
        let waited = clock.elapsed();
        waits.push(waited);
        polls += 1;
        total += waited;
        worst = worst.max(waited);
        since = result["revision"].clone();
        finished = result["queue_guard"]["busy"] == false || {
            let state = engine.shared.state.lock().unwrap();
            state.jobs.iter().all(|job| terminal(&job.state))
        };
    }
    let elapsed = start.elapsed();
    let done = {
        let state = engine.shared.state.lock().unwrap();
        state.jobs[0]
            .entries
            .iter()
            .filter(|entry| entry.state == TransferState::Done && entry.kind != "directory")
            .count()
    };
    waits.sort();
    println!(
        "many_small_files flat={flat} total={count} done={done} finished={finished} seconds={:.1} files_per_s={:.0} written_mib={:.0} polls={polls} poll_mean_ms={:.0} poll_p95_ms={:.0} poll_worst_ms={:.0}",
        elapsed.as_secs_f64(),
        done as f64 / elapsed.as_secs_f64(),
        (written() - before) as f64 / 1048576.0,
        total.as_secs_f64() * 1000.0 / f64::from(polls),
        waits[waits.len() * 95 / 100].as_secs_f64() * 1000.0,
        worst.as_secs_f64() * 1000.0,
    );
    engine.request(r#"{"command":"cancel_all"}"#).unwrap();
    wait(&engine, |state| {
        state["jobs"][0]["state"].as_str().is_some_and(terminal)
    });
    engine.request(r#"{"command":"shutdown"}"#).unwrap();
}
