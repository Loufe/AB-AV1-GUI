use std::{fs, io, path::Path};

#[test]
fn view_modules_delegate_colours_and_table_density_to_ui() -> io::Result<()> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    check_views(&source)
}

fn check_views(folder: &Path) -> io::Result<()> {
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        if path.is_dir() {
            if !path.ends_with("ui") {
                check_views(&path)?;
            }
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let source = fs::read_to_string(&path)?;
            for local_style in ["Color32::", "color_hex!", ".row_height(", ".header_height("] {
                assert!(
                    !source.contains(local_style),
                    "Use shared ui styling for {local_style} in {}",
                    path.display()
                );
            }
        }
    }
    Ok(())
}
