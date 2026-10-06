use super::*;

#[test]
fn byte_ranges_support_open_ended_and_suffix_requests() {
    assert_eq!(parse_remote_byte_range("bytes=2-5", 10).unwrap(), (2, 5));
    assert_eq!(parse_remote_byte_range("bytes=7-", 10).unwrap(), (7, 9));
    assert_eq!(parse_remote_byte_range("bytes=-3", 10).unwrap(), (7, 9));
    assert!(parse_remote_byte_range("bytes=10-", 10).is_err());
    assert!(parse_remote_byte_range("bytes=0-1,4-5", 10).is_err());
}

#[test]
fn media_mime_validation_keeps_image_and_video_kinds_separate() {
    assert_eq!(
        remote_workspace_media_mime(Path::new("preview.png"), "image"),
        Some("image/png")
    );
    assert_eq!(
        remote_workspace_media_mime(Path::new("preview.mp4"), "video"),
        Some("video/mp4")
    );
    assert_eq!(
        remote_workspace_media_mime(Path::new("preview.mp4"), "image"),
        None
    );
}
