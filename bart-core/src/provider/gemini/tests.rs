#[test]
fn citations_resolve_against_their_own_grounding_block() {
    let part = |url: &str, claim: &str| crate::history::Part {
        content: crate::history::Content::Text("".into()),
        replay: Some(std::sync::Arc::new(
            serde_json::json!({"groundingMetadata": {
                "groundingChunks": [{"web": {"uri": url, "title": url}}],
                "groundingSupports": [{"segment": {"text": claim}, "groundingChunkIndices": [0]}],
            }}),
        )),
    };
    let mut result = super::super::search::SearchResult::default();
    super::collect_search(
        &[
            part("https://a.example", "claim A"),
            part("https://b.example", "claim B"),
        ],
        &mut result,
    );
    let claims: Vec<_> = result
        .sources
        .iter()
        .map(|source| (source.url.as_str(), source.claims.clone()))
        .collect();
    assert_eq!(
        claims,
        [
            ("https://a.example", vec!["claim A".to_owned()]),
            ("https://b.example", vec!["claim B".to_owned()]),
        ]
    );
}

#[test]
fn media_resolution_modes_and_media_kinds() {
    use crate::history::{Media, Message};
    use crate::provider::{
        Custom, History, HttpProtocol, ImageDetail, Modalities, Provider, Request, Tools,
        negotiate::MediaResolution,
    };

    use sha2::Digest as _;

    let dir = tempfile::tempdir().unwrap();
    let png_path = dir.path().join("frame.png");
    std::fs::write(&png_path, crate::history::test_support::PNG).unwrap();
    let media = |path: std::path::PathBuf, media_type: &str, bytes: &[u8]| {
        Message::Media(Media {
            number: 1,
            digest: sha2::Sha256::digest(bytes).into(),
            route: None,
            call_id: None,
            path,
            media_type: media_type.into(),
            label: String::new(),
            byte_len: bytes.len(),
        })
    };
    let history = [media(
        png_path,
        "image/png",
        crate::history::test_support::PNG,
    )];
    let provider = Provider::custom(
        "gemini",
        &Custom {
            protocol: HttpProtocol::Gemini,
            url: "https://generativelanguage.googleapis.com/v1beta".into(),
            key: true,
        },
    )
    .unwrap();
    let encode = |mode: MediaResolution| {
        let request = Request {
            provider: &provider,
            model: "custom-model",
            instructions: "",
            history: History::Slice(&history),
            tools: Tools::Functions(&[]),
            modalities: Modalities::vision(),
            tool_input: crate::preferences::InputMode::default(),
            service_tier: None,
            reasoning_effort: None,
            summaries: false,
            verbosity: None,
            image_detail: ImageDetail::High,
            max_output_tokens: None,
            cache: None,
        };
        super::body(&request, mode).unwrap()
    };

    let (per_part, sent) = encode(MediaResolution::PerPart);
    assert_eq!(sent, Some(MediaResolution::PerPart));
    assert_eq!(
        per_part["contents"][0]["parts"][0]["mediaResolution"]["level"],
        "MEDIA_RESOLUTION_HIGH"
    );
    assert!(per_part["generationConfig"]["mediaResolution"].is_null());

    let (global, sent) = encode(MediaResolution::Global);
    assert_eq!(sent, Some(MediaResolution::Global));
    assert!(global["contents"][0]["parts"][0]["mediaResolution"].is_null());
    assert_eq!(
        global["generationConfig"]["mediaResolution"],
        "MEDIA_RESOLUTION_HIGH"
    );

    let (omitted, sent) = encode(MediaResolution::Omit);
    assert_eq!(sent, None);
    assert!(omitted["contents"][0]["parts"][0]["mediaResolution"].is_null());
    assert!(omitted["generationConfig"]["mediaResolution"].is_null());

    assert_eq!(
        super::media_resolution_level("image/png"),
        Some("MEDIA_RESOLUTION_HIGH")
    );
    assert_eq!(
        super::media_resolution_level("application/pdf"),
        Some("MEDIA_RESOLUTION_MEDIUM")
    );
    assert_eq!(
        super::media_resolution_level("video/mp4"),
        Some("MEDIA_RESOLUTION_LOW")
    );
    assert_eq!(super::media_resolution_level("audio/wav"), None);

    let pdf_path = dir.path().join("doc.pdf");
    std::fs::write(&pdf_path, b"%PDF-1.4\n%%EOF\n").unwrap();
    let pdf_history = [media(pdf_path, "application/pdf", b"%PDF-1.4\n%%EOF\n")];
    let pdf_req = Request {
        provider: &provider,
        model: "custom-model",
        instructions: "",
        history: History::Slice(&pdf_history),
        tools: Tools::Functions(&[]),
        modalities: Modalities::vision(),
        tool_input: crate::preferences::InputMode::default(),
        service_tier: None,
        reasoning_effort: None,
        summaries: false,
        verbosity: None,
        image_detail: ImageDetail::High,
        max_output_tokens: None,
        cache: None,
    };
    let (pdf_global, sent) = super::body(&pdf_req, MediaResolution::Global).unwrap();
    assert_eq!(sent, Some(MediaResolution::Global));
    assert_eq!(
        pdf_global["generationConfig"]["mediaResolution"],
        "MEDIA_RESOLUTION_MEDIUM"
    );

    let path = dir.path().join("clip.mp4");
    let bytes = b"\0\0\0\x18ftypmp42\0\0\0\0mp42isom";
    std::fs::write(&path, bytes).unwrap();
    let video = [media(path, "video/mp4", bytes)];
    let req = Request {
        history: History::Slice(&video),
        ..pdf_req
    };
    let (global, sent) = super::body(&req, MediaResolution::Global).unwrap();
    assert_eq!(sent, Some(MediaResolution::Global));
    assert_eq!(
        global["generationConfig"]["mediaResolution"],
        "MEDIA_RESOLUTION_LOW"
    );
}
