mod common;

use std::fs;
use tempfile::TempDir;

use sitespeed_api::storage::StorageService;

async fn setup_service() -> StorageService {
    let cfg = common::start_s3_mock().await;
    StorageService::new_with_config(cfg).await.unwrap()
}

#[tokio::test]
async fn test_upload_and_download_file() {
    let svc = setup_service().await;
    let tmp_dir = TempDir::new().unwrap();
    let src_path = tmp_dir.path().join("test.txt");
    fs::write(&src_path, b"hello world").unwrap();

    svc.upload_file("test/test.txt", &src_path).await.unwrap();

    let dest_path = tmp_dir.path().join("downloaded.txt");
    svc.download_file("test/test.txt", &dest_path)
        .await
        .unwrap();

    let data = fs::read_to_string(&dest_path).unwrap();
    assert_eq!(data, "hello world");
}

#[tokio::test]
async fn test_upload_bytes_and_get_file() {
    let svc = setup_service().await;
    let content = "stream content here";

    svc.upload_bytes("stream/data.txt", content.as_bytes().to_vec())
        .await
        .unwrap();

    let stored = svc.get_file("stream/data.txt").await.unwrap();
    assert_eq!(stored.data.as_ref(), content.as_bytes());
    assert!(stored.last_modified.is_some());
    assert!(stored.etag.is_some());
}

#[tokio::test]
async fn test_delete_file() {
    let svc = setup_service().await;
    let tmp_dir = TempDir::new().unwrap();
    let src_path = tmp_dir.path().join("to-delete.txt");
    fs::write(&src_path, b"delete me").unwrap();

    svc.upload_file("delete/file.txt", &src_path).await.unwrap();
    svc.delete_file("delete/file.txt").await.unwrap();

    assert!(svc.get_file("delete/file.txt").await.is_err());
}

#[tokio::test]
async fn test_get_file_not_found() {
    let svc = setup_service().await;
    assert!(svc.get_file("nonexistent/file.txt").await.is_err());
}

#[tokio::test]
async fn test_download_file_not_found() {
    let svc = setup_service().await;
    let tmp_dir = TempDir::new().unwrap();
    let dest = tmp_dir.path().join("nope.txt");
    assert!(
        svc.download_file("nonexistent/file.txt", &dest)
            .await
            .is_err()
    );
}
