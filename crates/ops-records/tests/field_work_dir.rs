//! G6-20 work directories: what a COLMAP run left in `<data>/field-analysis/` is removed when the
//! analyser opens, as nothing runs then. The directory lies outside the sortie archive.

mod field_support;
mod support;

use field_support::field;

#[tokio::test(start_paused = true)]
async fn work_dir_outside_archive_cleared_on_open() {
    let field = field().await;
    let root = field.kept.dir.path().join("field-analysis");
    assert!(
        !root.starts_with(field.kept.archive.root()),
        "the work directories are not in the archive"
    );
    let left = root.join("7").join("sparse").join("0");
    std::fs::create_dir_all(&left).unwrap();
    std::fs::write(left.join("images.bin"), b"left by a run that died").unwrap();
    std::fs::write(root.join("7").join("project.ini"), b"[General]\n").unwrap();

    let field = field.restart().await;
    assert!(
        !field.kept.dir.path().join("field-analysis").exists(),
        "every work directory a dead run left is gone"
    );
}
