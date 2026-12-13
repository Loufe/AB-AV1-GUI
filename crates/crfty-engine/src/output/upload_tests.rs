use std::{fs, io};

use crfty_core::VideoExtension;

use super::*;
use crate::scan::expand_inputs;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn prepare(root: &Path, replacement: Replacement) -> Result<OutputTransaction, OutputError> {
    let manager = OutputManager::new(FixtureByteInspector);
    let input = root.join("input.mkv");
    let destination = if replacement == Replacement::ReplaceInPlace {
        input.clone()
    } else {
        root.join("result.mkv")
    };
    let mut transaction = manager.plan(RunId(2), &input, &destination, replacement, false)?;
    transaction.state = OutputState::StagingCreated {
        initial: manager.create_staging(&transaction)?,
    };
    Ok(transaction)
}

#[test]
fn failed_final_sync_cannot_authorize_publication_or_retirement() -> TestResult {
    let manager = OutputManager::new(FixtureByteInspector);
    for replacement in [
        Replacement::KeepOriginal,
        Replacement::ReplaceInPlace,
        Replacement::RetireOriginal,
    ] {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::write(root.join("input.mkv"), b"original")?;
        let tx = prepare(root, replacement)?;
        let mut upload = manager.open_upload_stage(&tx)?;
        upload.begin(5)?;
        upload.write_chunk(b"video")?;
        let result = upload.finish_with(5, |file| {
            assert_eq!(file.metadata()?.len(), 5);
            Err(io::ErrorKind::StorageFull.into())
        });
        assert_eq!(
            result.err().map(|err| err.kind()),
            Some(io::ErrorKind::StorageFull)
        );
        let extensions = [VideoExtension::Mkv].into();
        let inputs = [root.to_owned(), tx.staging.clone()];
        let files = expand_inputs(&inputs, &extensions);
        assert!(files.iter().map(|file| &file.path).eq([&tx.input]));
        drop(upload);
        assert!(matches!(
            manager.abandon_intent(&tx)?,
            OutputDelta::AbandonStagingIntent { .. }
        ));
        assert_eq!(fs::read(&tx.input)?, b"original");
        assert!(tx.input == tx.final_path || !tx.final_path.exists());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn replaced_or_aliased_stage_never_receives_authority() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::write(root.join("input.mkv"), b"original")?;
    let manager = OutputManager::new(FixtureByteInspector);
    let tx = prepare(root, Replacement::KeepOriginal)?;
    let mut upload = manager.open_upload_stage(&tx)?;
    assert_eq!(
        upload.begin(u64::MAX).err().map(|err| err.kind()),
        Some(io::ErrorKind::StorageFull)
    );
    let alias = root.join("alias");
    fs::hard_link(&tx.staging, &alias)?;
    assert!(upload.begin(5).is_err());
    fs::remove_file(&alias)?;
    upload.begin(5)?;
    fs::rename(&tx.staging, &alias)?;
    fs::write(&tx.staging, b"unrelated")?;
    upload.write_chunk(b"video")?;
    assert!(upload.finish(5).is_err());
    assert!(manager.abandon_intent(&tx).is_err());
    assert!(manager.open_upload_stage(&tx).is_err());
    assert_eq!(fs::read(&tx.staging)?, b"unrelated");
    assert_eq!(fs::read(&tx.input)?, b"original");
    assert!(!tx.final_path.exists());
    Ok(())
}
