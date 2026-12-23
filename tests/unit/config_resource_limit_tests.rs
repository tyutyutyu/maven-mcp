use super::*;

#[test]
fn xml_structural_and_aggregate_boundaries() {
    let nested = |n: usize| format!("{}{}", "<a>".repeat(n), "</a>".repeat(n));
    validate_xml_structure(&nested(MAX_XML_DEPTH)).unwrap();
    assert!(
        validate_xml_structure(&nested(MAX_XML_DEPTH + 1))
            .unwrap_err()
            .to_string()
            .contains("MAX_XML_DEPTH")
    );
    validate_xml_structure(&format!("<a>{}</a>", "<b/>".repeat(MAX_XML_ELEMENTS - 1))).unwrap();
    assert!(
        validate_xml_structure(&format!("<a>{}</a>", "<b/>".repeat(MAX_XML_ELEMENTS)))
            .unwrap_err()
            .to_string()
            .contains("MAX_XML_ELEMENTS")
    );
    let root = tempfile::TempDir::new().unwrap();
    let path = root.path().join("a.xml");
    std::fs::write(&path, "<a/>").unwrap();
    read_bounded_xml_with_limit(&path, usize::MAX).unwrap();
    assert!(validate_resource_limit("MAX_XML_BYTES", usize::MAX, MAX_XML_TOTAL_BYTES).is_err());
    let mut budget = XmlBudget {
        bytes: MAX_XML_TOTAL_BYTES - 4,
        files: 0,
        ..XmlBudget::default()
    };
    budget.read(&path).unwrap();
    assert!(
        budget
            .read(&path)
            .unwrap_err()
            .to_string()
            .contains("MAX_XML_TOTAL_BYTES")
    );
    let mut budget = XmlBudget {
        bytes: 0,
        files: MAX_XML_FILES - 1,
        ..XmlBudget::default()
    };
    budget.read(&path).unwrap();
    assert!(
        budget
            .read(&path)
            .unwrap_err()
            .to_string()
            .contains("MAX_XML_FILES")
    );
}

#[test]
fn xml_reads_accept_the_limit_and_reject_one_byte_more() {
    let directory = std::env::temp_dir().join(format!("xml-limit-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("a.xml");
    std::fs::write(&path, "<a/>").unwrap();
    assert_eq!(read_bounded_xml_with_limit(&path, 4).unwrap(), "<a/>");
    let error = read_bounded_xml_with_limit(&path, 3).unwrap_err();
    assert!(error.to_string().contains("MAX_XML_BYTES"));
    std::fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn a_report_pipe_is_read_once_written_and_never_waited_for_beyond_the_deadline() {
    let root = tempfile::TempDir::new().unwrap();
    let pipe = root.path().join("a.xml");
    let status = std::process::Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .unwrap();
    assert!(status.success());

    let writer_path = pipe.clone();
    let writer = std::thread::spawn(move || std::fs::write(writer_path, "<a/>").unwrap());
    assert_eq!(XmlBudget::default().read_report(&pipe).unwrap(), "<a/>");
    writer.join().unwrap();

    // One deadline for all pipes of a budget: after it, no further pipe is waited for.
    let mut budget = XmlBudget {
        pipe_deadline: Some(Instant::now() + Duration::from_millis(50)),
        ..XmlBudget::default()
    };
    for _ in 0..2 {
        let error = budget.read_report(&pipe).unwrap_err();
        assert!(format!("{error:#}").contains("not written and closed in time"));
    }
}
