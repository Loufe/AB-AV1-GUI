use std::{
    ffi::OsStr,
    fs,
    os::unix::{
        ffi::OsStrExt,
        fs::{PermissionsExt, symlink},
    },
    path::Path,
    sync::mpsc,
    time::{Duration, Instant},
};

use crfty_core::{
    ExecutionSettings, OutputTarget, OverwriteDecision, SkipKind, queue_projection::AddSummary,
};
use crfty_engine::{
    coordinator::{EngineConfig, EngineRuntime, SleepPolicy, ToolsConfig},
    driver::DriverEvent,
    libraries::Libraries,
};

use super::*;
use crate::{host::Host, wire::Request};

/// The reply only accepts an add. Its outcome arrives through the queue view.
fn add(host: &Host, request: Request) -> TestResult<AddOutcome> {
    assert_eq!(host.handle(request), Response::Accepted);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let Response::View(page) = host.handle(Request::View { offset: 0 }) else {
            return Err("missing page".into());
        };
        if let Some(AddStatus::Finished(outcome)) = page.add {
            return Ok(outcome);
        }
        if Instant::now() >= deadline {
            return Err("add did not finish".into());
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_slow_add_is_accepted_at_once_and_reported_when_it_settles() -> TestResult {
    let adds = Adds::default();
    assert_eq!(adds.status(), None);
    let (release, slow_storage) = mpsc::channel::<()>();
    let summary = AddSummary {
        added: 3,
        skipped: vec![(SkipKind::AlreadyQueued, 1)],
        unavailable: 0,
    };
    let reported = summary.clone();
    assert_eq!(
        adds.start(move || {
            let _ = slow_storage.recv();
            AddOutcome::Added(reported)
        }),
        Response::Accepted
    );
    assert_eq!(adds.status(), Some(AddStatus::Running));
    assert_eq!(adds.start(|| AddOutcome::Unknown), Response::Rejected);
    release.send(())?;
    adds.join();
    assert_eq!(
        adds.status(),
        Some(AddStatus::Finished(AddOutcome::Added(summary)))
    );
    assert_eq!(adds.start(|| AddOutcome::Rejected), Response::Accepted);
    adds.join();
    assert_eq!(
        adds.status(),
        Some(AddStatus::Finished(AddOutcome::Rejected))
    );
    Ok(())
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn config(base: &Path) -> EngineConfig {
    EngineConfig {
        data_dir: base.join("data"),
        config_path: base.join("data/config.json"),
        tools: ToolsConfig::Discover(Default::default()),
        execution: ExecutionSettings::default(),
    }
}

fn start(base: &Path) -> TestResult<EngineRuntime> {
    let libraries = Libraries::restricted(
        [("Films".to_owned(), base.join("input"))].into(),
        [("Converted".to_owned(), base.join("output"))].into(),
    )?;
    Ok(EngineRuntime::start_with_options(
        config(base),
        None,
        SleepPolicy::Allow,
        crfty_engine::coordinator::EngineOptions {
            libraries,
            ..Default::default()
        },
        || {},
    )?)
}

fn select(
    host: &Host,
    role: LibraryRole,
    directory: Option<&FileRef>,
    name: &str,
) -> TestResult<FileRef> {
    let reply = host.handle(Request::Browse {
        role,
        directory: directory.cloned(),
        offset: 0,
    });
    let json = serde_json::to_string(&reply)?;
    assert!(!json.contains("/input") && !json.contains("/output"));
    let Response::Listing(listing) = reply else {
        return Err("expected a listing".into());
    };
    listing
        .entries
        .into_iter()
        .find(|entry| entry.name == name)
        .map(|entry| entry.id)
        .ok_or_else(|| "missing entry".into())
}

#[test]
fn linux_names_and_folder_layout_survive_restart_but_references_do_not() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path();
    let input = base.join("input");
    let output = base.join("output");
    fs::create_dir_all(input.join("series/one"))?;
    fs::create_dir_all(output.join("videos"))?;
    fs::write(input.join("CON:clip?.mkv"), b"clip")?;
    fs::write(input.join("series/one/show.mp4"), b"episode")?;
    fs::write(input.join("series/one/note.txt"), b"ignored")?;
    fs::write(
        input
            .join("series")
            .join(OsStr::from_bytes(b"invalid-\xff.mp4")),
        b"not unicode",
    )?;
    let (owner, connection) = start(base)?.into_parts();
    let host = Host::start(connection)?;
    let films = select(&host, LibraryRole::Input, None, "Films")?;
    let converted = select(&host, LibraryRole::Output, None, "Converted")?;
    let destination = select(&host, LibraryRole::Output, Some(&converted), "videos")?;
    let source = select(&host, LibraryRole::Input, Some(&films), "CON:clip?.mkv")?;
    let request = Request::Add {
        source,
        destination: destination.clone(),
    };
    assert_eq!(
        add(&host, request)?,
        AddOutcome::Added(AddSummary {
            added: 1,
            ..AddSummary::default()
        })
    );
    let folder = select(&host, LibraryRole::Input, Some(&films), "series")?;
    assert_eq!(
        add(
            &host,
            Request::Add {
                source: folder,
                destination
            }
        )?,
        AddOutcome::Added(AddSummary {
            added: 1,
            skipped: vec![(SkipKind::PathNotPersistable, 1)],
            unavailable: 0,
        })
    );
    let Response::View(page) = host.handle(Request::View { offset: 0 }) else {
        return Err("missing page".into());
    };
    assert_eq!(page.queue.pending, 2);
    assert_eq!(fs::read_dir(output.join("videos"))?.count(), 0);
    host.shutdown()?;
    owner.shutdown()?;

    assert!(EngineRuntime::start(config(base)).is_err());
    let (owner, connection) = start(base)?.into_parts();
    let DriverEvent::Snapshot(snapshot) = connection.events.recv()? else {
        return Err("expected startup snapshot".into());
    };
    let [single, folder] = snapshot.durable.queue.as_slice() else {
        return Err("queue did not survive restart".into());
    };
    assert_eq!(single.input, input.join("CON:clip?.mkv"));
    assert_eq!(folder.input, input.join("series/one/show.mp4"));
    for (item, source_root) in [(single, None), (folder, Some(input.join("series")))] {
        assert_eq!(
            item.parameters.output_target,
            OutputTarget::SeparateFolder {
                directory: output.join("videos"),
                source_root
            }
        );
        assert_eq!(item.parameters.overwrite, OverwriteDecision::Deny);
    }
    let mut fresh = Browser::default();
    assert_eq!(
        fresh.list(&connection.commands, LibraryRole::Input, Some(films), 0),
        Err(FileError::Expired)
    );
    owner.shutdown()?;
    Ok(())
}

#[test]
fn expansion_reports_unavailable_children_separately_from_policy_skips() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path();
    let input = base.join("input");
    fs::create_dir_all(input.join("season"))?;
    fs::create_dir(base.join("output"))?;
    fs::write(input.join("episode.mkv"), b"clip")?;
    let locked = input.join("season/locked.mkv");
    fs::write(&locked, b"clip")?;
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000))?;
    // A privileged test process may still read a mode-zero file.
    let unavailable = match fs::File::open(&locked) {
        Ok(_) => 0,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => 1,
        Err(error) => return Err(error.into()),
    };
    let (owner, connection) = start(base)?.into_parts();
    let host = Host::start(connection)?;
    let source = select(&host, LibraryRole::Input, None, "Films")?;
    let destination = select(&host, LibraryRole::Output, None, "Converted")?;
    let request = Request::Add {
        source,
        destination,
    };
    let first = add(&host, request.clone())?;
    assert_eq!(
        first,
        AddOutcome::Added(AddSummary {
            added: 2 - unavailable,
            skipped: Vec::new(),
            unavailable,
        })
    );
    assert!(!serde_json::to_string(&first)?.contains("locked"));
    assert_eq!(
        add(&host, request)?,
        AddOutcome::Added(AddSummary {
            added: 0,
            skipped: vec![(SkipKind::AlreadyQueued, 2 - unavailable)],
            unavailable,
        })
    );
    host.shutdown()?;
    owner.shutdown()?;
    Ok(())
}

#[test]
fn recheck_roles_permissions_and_swapped_directories_before_submission() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path();
    let input = base.join("input");
    let output = base.join("output");
    fs::create_dir_all(input.join("inner"))?;
    fs::create_dir_all(&output)?;
    fs::create_dir(base.join("outside"))?;
    fs::write(input.join("inner/movie.mkv"), b"clip")?;
    fs::write(base.join("outside/movie.mkv"), b"outside")?;
    symlink(base.join("outside"), input.join("link"))?;
    fs::hard_link(base.join("outside/movie.mkv"), input.join("alias.mkv"))?;
    let (owner, connection) = start(base)?.into_parts();
    let host = Host::start(connection)?;
    let films = select(&host, LibraryRole::Input, None, "Films")?;
    let destination = select(&host, LibraryRole::Output, None, "Converted")?;
    assert!(select(&host, LibraryRole::Input, Some(&films), "alias.mkv").is_err());
    assert!(select(&host, LibraryRole::Input, Some(&films), "link").is_err());
    let inner = select(&host, LibraryRole::Input, Some(&films), "inner")?;
    let source = select(&host, LibraryRole::Input, Some(&inner), "movie.mkv")?;
    assert_eq!(
        host.handle(Request::Add {
            source: source.clone(),
            destination: films.clone()
        }),
        Response::FileError(FileError::Denied)
    );
    assert_eq!(
        host.handle(Request::Add {
            source: FileRef("../outside/movie.mkv".to_owned()),
            destination: destination.clone()
        }),
        Response::FileError(FileError::Expired)
    );
    let request = Request::Add {
        source,
        destination,
    };
    fs::set_permissions(&output, fs::Permissions::from_mode(0o555))?;
    assert_eq!(
        add(&host, request.clone())?,
        AddOutcome::FileError(FileError::Denied)
    );
    fs::set_permissions(&output, fs::Permissions::from_mode(0o755))?;
    fs::rename(input.join("inner"), input.join("moved"))?;
    symlink(base.join("outside"), input.join("inner"))?;
    assert!(matches!(add(&host, request)?, AddOutcome::FileError(_)));
    assert!(matches!(
        host.handle(Request::Browse {
            role: LibraryRole::Input,
            directory: Some(inner),
            offset: 0
        }),
        Response::FileError(_)
    ));
    let Response::View(view) = host.handle(Request::View { offset: 0 }) else {
        return Err("missing page".into());
    };
    assert_eq!(view.queue.total, 0);
    host.shutdown()?;
    owner.shutdown()?;
    Ok(())
}

mod workflows;
