use proptest::{prelude::*, sample::select};

use super::*;
use crate::property_config::config;

const RESULT_ID: &str = "r0123456789abcdef3";

/// Any text, with many of the characters that JSON escapes and of every UTF-8 width.
fn any_json_text() -> impl Strategy<Value = String> {
    let character = prop_oneof![
        3 => any::<char>(),
        1 => select(&[
            'a', ' ', '"', '\\', '\n', '\r', '\t', '\u{0}', '\u{8}', '\u{c}', '\u{1f}',
            '\u{7f}', 'é', '€', '\u{2028}', '\u{10400}', WIDEST_FRAGMENT_CHARACTER,
        ][..]),
    ];
    prop::collection::vec(character, 1..600).prop_map(|characters| characters.into_iter().collect())
}

fn response_len(page: &ToolResultPage) -> usize {
    page_response_len(page).unwrap()
}

/// The response bytes of the largest page of `json` without its fragment.
fn skeleton_len(json: &str) -> usize {
    response_len(&ToolResultPage {
        offset: json.len(),
        fragment: String::new(),
        next_cursor: Some(encode_cursor(RESULT_ID, json.len())),
        complete: false,
        total_bytes: json.len(),
    })
}

proptest! {
    #![proptest_config(config(128))]

    #[test]
    fn page_fragments_concatenate_to_the_original(
        json in any_json_text(),
        // At least the most that one character can cost, so every page makes progress.
        room in 13..2_000usize,
    ) {
        let limit = skeleton_len(&json) + room;
        let mut rebuilt = String::new();
        let mut offset = 0;
        loop {
            let page = fit_page(&json, offset, RESULT_ID, limit).unwrap();
            prop_assert!(response_len(&page) <= limit);
            prop_assert_eq!(page.offset, rebuilt.len());
            prop_assert_eq!(page.total_bytes, json.len());
            prop_assert!(!page.fragment.is_empty());
            rebuilt.push_str(&page.fragment);
            let Some(cursor) = page.next_cursor else {
                prop_assert!(page.complete);
                break;
            };
            prop_assert!(!page.complete);
            let next = decode_cursor(RESULT_ID, &cursor, &json);
            prop_assert_eq!(next, Some(rebuilt.len()));
            offset = rebuilt.len();
        }
        prop_assert_eq!(rebuilt, json);
    }

    #[test]
    fn a_page_of_any_size_limit_fits_or_is_an_error(
        json in any_json_text(),
        limit in 0..2_000usize,
    ) {
        match fit_page(&json, 0, RESULT_ID, limit) {
            Ok(page) => {
                prop_assert!(response_len(&page) <= limit);
                prop_assert!(!page.fragment.is_empty());
                prop_assert!(json.starts_with(&page.fragment));
            }
            Err(error) => prop_assert_eq!(error, PageError::LimitTooSmall),
        }
    }

    #[test]
    fn the_cost_of_a_fragment_is_what_it_adds_to_the_response(json in any_json_text()) {
        let with_fragment = |fragment: &str| ToolResultPage {
            offset: 0,
            fragment: fragment.to_owned(),
            next_cursor: None,
            complete: true,
            total_bytes: json.len(),
        };
        let cost = json.chars().map(response_cost).sum::<usize>();
        prop_assert_eq!(
            response_len(&with_fragment(&json)) - response_len(&with_fragment("")),
            cost
        );
    }

    #[test]
    fn a_cursor_is_accepted_only_at_a_character_boundary_before_the_end(
        json in any_json_text(),
        offset in 0..3_000usize,
        cursor in any::<String>(),
    ) {
        let decoded = decode_cursor(RESULT_ID, &encode_cursor(RESULT_ID, offset), &json);
        let valid = offset < json.len() && json.is_char_boundary(offset);
        prop_assert_eq!(decoded, valid.then_some(offset));
        prop_assert_eq!(decode_cursor(RESULT_ID, &cursor, &json), None);
    }
}
