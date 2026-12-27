use proptest::{prelude::*, sample::select};

use super::*;
use crate::property_config::config;

/// Pieces that open, close or look like the constructs the lexer and the outline handle.
const FRAGMENTS: &[&str] = &[
    "\"",
    "\"\"\"",
    "'",
    "`",
    "/*",
    "*/",
    "//",
    "\\",
    "${",
    "$",
    "{",
    "}",
    "(",
    ")",
    "[",
    "]",
    "<",
    ">",
    "->",
    ".",
    "...",
    ",",
    ";",
    ":",
    "=",
    "?",
    "@",
    "&",
    " ",
    "\n",
    "\r\n",
    "class ",
    "interface ",
    "enum ",
    "record ",
    "object ",
    "companion ",
    "constructor",
    "fun ",
    "val ",
    "var ",
    "vararg ",
    "suspend ",
    "extends ",
    "C",
    "m",
    "x",
    "1",
    "1.5",
    "é",
    "\u{2028}",
    "\u{10400}",
];

fn language() -> impl Strategy<Value = SourceLanguage> {
    select(&[SourceLanguage::Java, SourceLanguage::Kotlin][..])
}

fn source_soup() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        8 => select(FRAGMENTS).prop_map(str::to_owned),
        1 => any::<char>().prop_map(String::from),
    ];
    prop::collection::vec(piece, 0..80).prop_map(|pieces| pieces.concat())
}

fn newlines(text: &str) -> usize {
    text.matches('\n').count()
}

/// Arbitrary text, or a type body around it so that the outline reaches its members.
fn outline_source() -> impl Strategy<Value = String> {
    (
        select(&["", "class C {\n", "class C(", "enum C {", "record C("][..]),
        source_soup(),
    )
        .prop_map(|(head, body)| format!("{head}{body}"))
}

/// One code token that is complete on its own, and the same token in every context.
fn lexeme(language: SourceLanguage) -> BoxedStrategy<String> {
    let common = prop_oneof![
        "[a-zA-Z_$éλ][a-zA-Z0-9_$éλ]{0,6}",
        "[0-9]{1,4}(\\.[0-9]{1,3})?[Lf]?",
        select(
            &[
                "(", ")", "{", "}", "[", "]", "<", ">", ",", ";", ".", "=", "+", "-", "*", "/",
                "?", ":", "@", "&", "|", "!", "%", "->",
            ][..]
        )
        .prop_map(str::to_owned),
        "\"([a-z {}()\\[\\];,./*'é]|\\\\[\"\\\\n]){0,12}\"",
        "'([a-z{}()/*\"]|\\\\['\\\\n])'",
    ];
    match language {
        SourceLanguage::Java => prop_oneof![
            8 => common,
            // A text block, whose quotes and comment markers are content.
            1 => "\"\"\"\n([a-z {}();/*'\n]|\"[a-z]|\\\\\"){0,16}\"\"\"",
        ]
        .boxed(),
        SourceLanguage::Kotlin => prop_oneof![
            8 => common,
            1 => "`[a-z {}/*\"']{1,8}`",
            1 => "\"\"\"([a-z {}();/*'\n\\\\]|\"[a-z]){0,16}\"\"\"",
            // A template that holds braces, strings and comment markers.
            1 => "\"a\\$\\{ f \\{ \"\\}//\" /\\* \\} \\*/ '\\{' \\} \\}b\"",
        ]
        .boxed(),
    }
}

/// Whitespace and comments; it starts with whitespace, so that it never joins a `/` before it.
fn trivia(language: SourceLanguage) -> impl Strategy<Value = String> {
    let pieces: &[&str] = match language {
        SourceLanguage::Java => &[
            " ",
            "\t",
            "\n",
            "\r\n",
            "/**/",
            "/* \" ' ` { ( */",
            "/*\n * } \"\"\"\n */",
            "// \" } ) /* \n",
            "/* /* */",
        ],
        SourceLanguage::Kotlin => &[
            " ",
            "\t",
            "\n",
            "\r\n",
            "/**/",
            "/* \" ' ` { ( ${ */",
            "/*\n * } \"\"\"\n */",
            "// \" } ) /* \n",
            "/* /* } */ \" */",
        ],
    };
    prop::collection::vec(select(pieces), 0..3).prop_map(|pieces| format!(" {}", pieces.concat()))
}

fn texts<'a>(source: &'a str, tokens: &[Token]) -> Vec<&'a str> {
    tokens
        .iter()
        .map(|token| &source[token.start..token.end])
        .collect()
}

/// Lexemes of one language, each with the trivia that precedes it in the changed source.
fn spaced_lexemes() -> impl Strategy<Value = (SourceLanguage, Vec<(String, String)>, String)> {
    language().prop_flat_map(|language| {
        (
            Just(language),
            prop::collection::vec((trivia(language), lexeme(language)), 0..40),
            trivia(language),
        )
    })
}

/// A parameter as written in source and as erased in a descriptor.
#[derive(Debug, Clone)]
struct Parameter {
    /// The tokens of the parameter, `{name}` standing for its name.
    source: Vec<String>,
    descriptor: String,
}

fn tokens_of(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_owned).collect()
}

fn java_parameter() -> impl Strategy<Value = Parameter> {
    let base = select(
        &[
            ("byte", "B"),
            ("char", "C"),
            ("double", "D"),
            ("float", "F"),
            ("int", "I"),
            ("long", "J"),
            ("short", "S"),
            ("boolean", "Z"),
            ("String", "Ljava/lang/String;"),
            ("java . lang . String", "Ljava/lang/String;"),
            ("List < String >", "Ljava/util/List;"),
            (
                "java . util . Map < String , java . util . List < int [ ] > >",
                "Ljava/util/Map;",
            ),
            ("Class < ? extends Number >", "Ljava/lang/Class;"),
            ("Outer . Entry", "Lp/Outer$Entry;"),
            // Type variables of the class and the method, erased to their first bound.
            ("T", "Ljava/lang/Object;"),
            ("N", "Ljava/lang/Number;"),
        ][..],
    );
    let modifier = select(&["", "final", "@ Ann", "@ Ann ( \"),(\" ) final"][..]);
    (base, modifier, 0..3usize, 0..3usize).prop_map(
        |((source, descriptor), modifier, dimensions, name_dimensions)| {
            let mut tokens = tokens_of(modifier);
            tokens.extend(tokens_of(source));
            tokens.extend(tokens_of(&"[ ] ".repeat(dimensions)));
            tokens.push("{name}".to_owned());
            tokens.extend(tokens_of(&"[ ] ".repeat(name_dimensions)));
            Parameter {
                source: tokens,
                descriptor: format!("{}{descriptor}", "[".repeat(dimensions + name_dimensions)),
            }
        },
    )
}

fn kotlin_parameter() -> impl Strategy<Value = Parameter> {
    let base = select(
        &[
            ("Int", "I"),
            ("Int ?", "Ljava/lang/Integer;"),
            ("Long", "J"),
            ("Boolean", "Z"),
            ("Char ?", "Ljava/lang/Character;"),
            ("String", "Ljava/lang/String;"),
            ("String ?", "Ljava/lang/String;"),
            ("Any", "Ljava/lang/Object;"),
            ("List < Int >", "Ljava/util/List;"),
            ("MutableMap < String , List < Int > >", "Ljava/util/Map;"),
            ("IntArray", "[I"),
            ("Array < String >", "[Ljava/lang/String;"),
            ("Array < out Int >", "[Ljava/lang/Integer;"),
            ("Array < * >", "[Ljava/lang/Object;"),
            (
                "( Int , String ) -> Unit",
                "Lkotlin/jvm/functions/Function2;",
            ),
            ("T", "Ljava/lang/Object;"),
            ("N", "Ljava/lang/Number;"),
        ][..],
    );
    let default = select(&["", "= TODO ( )", "= f ( 1 , 2 )"][..]);
    (base, any::<bool>(), default).prop_map(|((source, descriptor), vararg, default)| {
        let mut tokens = tokens_of(if vararg { "vararg" } else { "" });
        tokens.extend(tokens_of("{name} :"));
        tokens.extend(tokens_of(source));
        tokens.extend(tokens_of(default));
        // A `vararg Int` is an `int[]`, as `IntArray` is.
        let descriptor = if vararg {
            format!("[{descriptor}")
        } else {
            descriptor.to_owned()
        };
        Parameter {
            source: tokens,
            descriptor,
        }
    })
}

fn int_parameter(language: SourceLanguage) -> Parameter {
    Parameter {
        source: tokens_of(match language {
            SourceLanguage::Java => "int {name}",
            SourceLanguage::Kotlin => "{name} : Int",
        }),
        descriptor: "I".to_owned(),
    }
}

fn descriptor_of(parameters: &[Parameter]) -> String {
    let parameters = parameters
        .iter()
        .map(|parameter| parameter.descriptor.as_str())
        .collect::<String>();
    format!("({parameters})V")
}

/// The tokens of one method `m` whose body calls `marker`.
fn method(language: SourceLanguage, parameters: &[Parameter], marker: &str) -> Vec<String> {
    let mut tokens = tokens_of(match language {
        SourceLanguage::Java => "< N extends Number > void m (",
        SourceLanguage::Kotlin => "fun < N : Number > m (",
    });
    for (index, parameter) in parameters.iter().enumerate() {
        if index > 0 {
            tokens.push(",".to_owned());
        }
        let name = format!("a{index}");
        tokens.extend(
            parameter
                .source
                .iter()
                .map(|token| token.replace("{name}", &name)),
        );
    }
    tokens.extend(tokens_of(&format!(") {{ {marker} ( ) ; }}")));
    tokens
}

/// Two overloads of `m`, the tokens of each separated by the generated trivia.
fn overloads(
    language: SourceLanguage,
    first: &[Parameter],
    second: &[Parameter],
    trivia: &[String],
) -> String {
    let mut trivia = trivia.iter().cycle();
    let mut join = |tokens: Vec<String>| {
        tokens
            .into_iter()
            .map(|token| format!("{}{token}", trivia.next().map_or(" ", String::as_str)))
            .collect::<String>()
    };
    let first = join(method(language, first, "first"));
    let second = join(method(language, second, "second"));
    format!("class C<T> {{\n{first}\n{second}\n}}\n")
}

fn locate_method(source: &str, language: SourceLanguage, descriptor: String) -> SliceOutcome {
    let candidate = DeclarationCandidate {
        kind: DeclarationKind::Method,
        name: "m".to_owned(),
        descriptor: Some(descriptor),
    };
    SourceOutline::parse(source, language).locate("p.C", &candidate, false)
}

fn overload_case()
-> impl Strategy<Value = (SourceLanguage, Vec<Parameter>, Vec<Parameter>, Vec<String>)> {
    language().prop_flat_map(|language| {
        let parameters = match language {
            SourceLanguage::Java => java_parameter().boxed(),
            SourceLanguage::Kotlin => kotlin_parameter().boxed(),
        };
        (
            Just(language),
            prop::collection::vec(parameters.clone(), 0..5),
            prop::collection::vec(parameters, 0..5),
            prop::collection::vec(trivia(language), 1..16),
        )
    })
}

proptest! {
    #![proptest_config(config(256))]

    #[test]
    fn tokens_are_ordered_slices_on_char_boundaries(
        source in source_soup(),
        language in language(),
    ) {
        let tokens = Lexer::tokenize(&source, language).tokens;
        let mut previous_end = 0;
        for token in &tokens {
            prop_assert!(previous_end <= token.start && token.start < token.end);
            prop_assert!(token.end <= source.len());
            prop_assert!(source.is_char_boundary(token.start));
            prop_assert!(source.is_char_boundary(token.end));
            prop_assert_eq!(token.line, newlines(&source[..token.start]));
            let before_last_byte = &source.as_bytes()[..token.end - 1];
            prop_assert_eq!(
                token.end_line,
                before_last_byte.iter().filter(|byte| **byte == b'\n').count()
            );
            previous_end = token.end;
        }
        let matching = match_brackets(&source, &tokens);
        prop_assert_eq!(matching.len(), tokens.len());
        for (index, partner) in matching.iter().enumerate() {
            let Some(partner) = *partner else { continue };
            prop_assert_eq!(matching[partner], Some(index));
            let (open, close) = (index.min(partner), index.max(partner));
            let pair = [
                &source[tokens[open].start..tokens[open].end],
                &source[tokens[close].start..tokens[close].end],
            ];
            let is_pair = matches!(pair, ["(", ")"] | ["[", "]"] | ["{", "}"]);
            prop_assert!(is_pair, "{:?}", pair);
            // Pairs nest; they never cross.
            for inner in matching[open + 1..close].iter().flatten() {
                prop_assert!(open < *inner && *inner < close);
            }
        }
    }

    #[test]
    fn located_slices_are_whole_lines_of_the_source(
        source in outline_source(),
        language in language(),
        class_name in select(&["p.C", "p.C$x", "p.m", "p.C$1"][..]),
        name in select(&["C", "m", "x"][..]),
        descriptor in prop::option::of(select(&["()V", "(I)V", "([Ljava/lang/String;)V"][..])),
    ) {
        let outline = SourceOutline::parse(&source, language);
        let lines = source.lines().collect::<Vec<_>>();
        for kind in [DeclarationKind::Class, DeclarationKind::Method, DeclarationKind::Field] {
            let candidate = DeclarationCandidate {
                kind,
                name: name.to_owned(),
                descriptor: descriptor.map(str::to_owned),
            };
            match outline.locate(class_name, &candidate, false) {
                SliceOutcome::Found(slice) => {
                    prop_assert!(1 <= slice.start_line && slice.start_line <= slice.end_line);
                    prop_assert!(slice.end_line <= lines.len());
                    prop_assert_eq!(
                        slice.source,
                        lines[slice.start_line - 1..slice.end_line].join("\n")
                    );
                    if let Some(documentation) = slice.documentation {
                        prop_assert!(1 <= documentation.start_line);
                        prop_assert!(documentation.start_line <= documentation.end_line);
                        prop_assert!(documentation.end_line <= slice.start_line.max(lines.len()));
                        prop_assert!(source.contains(&documentation.text));
                        prop_assert!(documentation.text.starts_with('/'));
                    }
                }
                SliceOutcome::Unresolved { candidate_lines, .. } => {
                    for line in candidate_lines {
                        prop_assert!(1 <= line && line <= lines.len());
                    }
                }
            }
        }
    }

    #[test]
    fn comments_and_whitespace_between_tokens_change_no_token(
        (language, lexemes, tail) in spaced_lexemes(),
    ) {
        let expected = lexemes.iter().map(|(_, lexeme)| lexeme.as_str()).collect::<Vec<_>>();
        let plain = expected.join(" ");
        let spaced = lexemes
            .iter()
            .map(|(trivia, lexeme)| format!("{trivia}{lexeme}"))
            .chain([tail])
            .collect::<String>();
        let plain_tokens = Lexer::tokenize(&plain, language).tokens;
        let spaced_tokens = Lexer::tokenize(&spaced, language).tokens;
        prop_assert_eq!(texts(&plain, &plain_tokens), expected.clone(), "{:?}", plain);
        prop_assert_eq!(texts(&spaced, &spaced_tokens), expected, "{:?}", spaced);
        prop_assert_eq!(
            plain_tokens.iter().map(|token| token.kind).collect::<Vec<_>>(),
            spaced_tokens.iter().map(|token| token.kind).collect::<Vec<_>>()
        );
        prop_assert_eq!(
            match_brackets(&plain, &plain_tokens),
            match_brackets(&spaced, &spaced_tokens)
        );
    }

    #[test]
    fn a_descriptor_selects_the_overload_with_the_same_erased_parameters(
        (language, first, mut second, trivia) in overload_case(),
    ) {
        let first_descriptor = descriptor_of(&first);
        // Equal erasures are no overloads, so the second method gets one parameter more.
        if first_descriptor == descriptor_of(&second) {
            second.push(int_parameter(language));
        }
        let second_descriptor = descriptor_of(&second);
        let source = overloads(language, &first, &second, &trivia);
        for (descriptor, marker, other) in [
            (first_descriptor.clone(), "first", "second"),
            (second_descriptor.clone(), "second", "first"),
        ] {
            let outcome = locate_method(&source, language, descriptor.clone());
            let SliceOutcome::Found(slice) = outcome else {
                return Err(TestCaseError::fail(format!("{descriptor}: {outcome:?} in {source}")));
            };
            prop_assert!(slice.source.contains(marker), "{}: {}", descriptor, source);
            prop_assert!(!slice.source.contains(other), "{}: {}", descriptor, source);
        }
        // One more parameter than the longer overload matches neither.
        let longer = first.len().max(second.len()) + 1;
        let unmatched = format!("({})V", "I".repeat(longer));
        let outcome = locate_method(&source, language, unmatched);
        let unproven = matches!(
            outcome,
            SliceOutcome::Unresolved { reason: UnresolvedDeclarationReason::Unproven, .. }
        );
        prop_assert!(unproven, "{:?} in {}", outcome, source);
    }

    #[test]
    fn descriptor_parsing_accepts_any_text(descriptor in "\\(?(\\[|L|;|I|/|\\$|\\)|.){0,32}") {
        let _ = descriptor_parameters(&descriptor);
    }
}

#[test]
fn an_unterminated_text_block_ends_on_the_last_line_of_the_source() {
    let source = "class C {\n    String x = \"\"\"\n";
    let candidate = DeclarationCandidate {
        kind: DeclarationKind::Class,
        name: "C".to_owned(),
        descriptor: None,
    };
    let outcome =
        SourceOutline::parse(source, SourceLanguage::Java).locate("p.C", &candidate, false);
    assert_eq!(
        outcome,
        SliceOutcome::Found(SourceSlice {
            start_line: 1,
            end_line: 2,
            source: "class C {\n    String x = \"\"\"".to_owned(),
            documentation: None,
        })
    );
}
