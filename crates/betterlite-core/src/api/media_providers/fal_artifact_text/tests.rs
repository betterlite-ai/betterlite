#![cfg(test)]

use rstest::rstest;
use sha2::{Digest as _, Sha256};

use super::{FatalCodecError, decode_artifact, parameter};

#[rstest]
#[case::jp("iso2022_jp", b"BJ", b"@B")]
#[case::jp1("iso2022_jp_1", b"BJ", b"@BD")]
#[case::jp2("iso2022_jp_2", b"ABFJ", b"@ABCD")]
#[case::jp3("iso2022_jp_3", b"B", b"BOP")]
#[case::jp2004("iso2022_jp_2004", b"B", b"BPQ")]
#[case::ext("iso2022_jp_ext", b"BIJ", b"@BD")]
#[case::kr("iso2022_kr", b"B", b"C")]
fn designation_finals(#[case] codec: &str, #[case] single: &[u8], #[case] double: &[u8]) {
    let check = |prefix: &[u8], accepted: &[u8]| {
        (b'@'..=b'Z').for_each(|mark| {
            let bytes = [prefix, &[mark]].concat();
            let valid = accepted.contains(&mark);
            let expected = if valid { "" } else { "\u{fffd}" };
            assert_eq!(
                decode_artifact(codec, &bytes).unwrap(),
                expected,
                "{bytes:?}"
            );
            assert_eq!(
                parameter::decode(codec, &bytes).unwrap().as_deref(),
                valid.then_some("")
            );
        });
    };
    check(b"\x1b(", single);
    check(b"\x1b)", single);
    check(b"\x1b$", double);
    check(b"\x1b$(", double);
    check(b"\x1b$)", double);
    check(b"\x1b.", if codec == "iso2022_jp_2" { single } else { &[] });
}

#[rstest]
#[case::g1_jp(
    "iso2022_jp",
    b"\x1b)J\\~\x1b$)BRequest timed out",
    "\\~Request timed out"
)]
#[case::g1_pairs("iso2022_jp", b"Request t\x1b$)Bim\x1b(Bed out", "Request timed out")]
#[case::literal_escape(
    "iso2022_jp",
    b"\x1b$B\x1bX\x1b(BRequest timed out",
    "\x1bXRequest timed out"
)]
#[case::revision_malformed(
    "iso2022_jp",
    b"\x1b&@Request timed out",
    "\u{fffd}&@Request timed out"
)]
#[case::revision_nested("iso2022_jp", b"\x1b&@\x1b0Done timed out", "\u{fffd}one timed out")]
#[case::roman_g0("iso2022_jp", b"\x1b(J\x1b)B\\\n~", "\u{a5}\n\u{203e}")]
#[case::rejected("iso2022_jp", b"\x1b(J\x1b(I\\", "\u{fffd}\u{a5}")]
#[case::through("iso2022_jp", b"\x1b$B!!\x1b[\xff@!!", "\u{3000}\x1b[\u{ff}@\u{3000}")]
#[case::literal_n("iso2022_jp", b"\x1b$B!!\x1bN!!", "\u{3000}\x1bN\u{3000}")]
#[case::late_final("iso2022_jp", b"\x1b(xtestAok", "\u{fffd}ok")]
#[case::revision_prefix("iso2022_jp", b"\x1b(.\x1b$B!!", "\u{3000}")]
#[case::revision_skip("iso2022_jp", b"\x1b&@XY!", "\u{fffd}!")]
#[case::revision_at("iso2022_jp", b"\x1b(@X", "\u{fffd}X")]
#[case::partial_g1("iso2022_jp", b"\x1b$)", "\u{fffd}")]
#[case::partial_max("iso2022_jp", b"\x1b(abcdef", "\u{fffd}")]
#[case::last_final("iso2022_jp", b"\x1b(1111111111111Bz", "\u{fffd}z")]
#[case::too_long("iso2022_jp", b"\x1b(11111111111111Bz", "\u{fffd}(11111111111111Bz")]
#[case::shift_kr("iso2022_kr", b"\x1b$)C\x0e0!\n0!\x0e0!\x0fA", "\u{ac00}\n0!\u{ac00}A")]
#[case::g0_kr("iso2022_kr", b"\x1b$C0!\x0e0!\x0f0!", "\u{ac00}0!\u{ac00}")]
#[case::redesignate("iso2022_kr", b"\x1b$)C\x0e0!\x1b)B0!", "\u{ac00}0!")]
#[case::kr_cr("iso2022_kr", b"\x1b$)C\x0e0!\r0!\n0!", "\u{ac00}\r\u{ac00}\n0!")]
#[case::kr_revision_literal("iso2022_kr", b"\x1b($\x1b$B", "\u{fffd}")]
#[case::jp_revision_literal("iso2022_jp", b"\x1b($\x1b$C", "\u{fffd}")]
#[case::jp1("iso2022_jp_1", b"\x1b$(D0!\x1b$)D0!", "\u{4e02}\u{4e02}")]
#[case::jp2(
    "iso2022_jp_2",
    b"\x1b$ADc\x1b$C0!\x1b$D0!",
    "\u{4f60}\u{ac00}\u{4e02}"
)]
#[case::greek(
    "iso2022_jp_2",
    b"\x1b.F\x1bNA\x1bN!\x1bN$\x1bN\xff",
    "\u{391}\u{2018}\u{fffd}\x7f"
)]
#[case::latin("iso2022_jp_2", b"\x1b.A\x1bN!\x1bN\x80", "\u{a1}\u{fffd}")]
#[case::g2_ascii("iso2022_jp_2", b"\x1b$B!!\x1bN!!!", "\u{3000}!\u{3000}")]
#[case::g2_preserves_g0("iso2022_jp_2", b"\x1b$B!!\x1b.A\x1bN!!!", "\u{3000}\u{a1}\u{3000}")]
#[case::ss2_control("iso2022_jp_2", b"\x1b.A\x1bN\x1b\x1bN\x0f", "\u{9b}\u{8f}")]
#[case::ss2_high("iso2022_jp_2", b"\x1bN\xff!", "\u{fffd}!")]
#[case::ss3_literal("iso2022_jp_2", b"\x1b$B!!\x1bO!!", "\u{3000}\x1bO\u{3000}")]
#[case::dummy_g0("iso2022_jp_2", b"\x1b(A!?\x1b(Fa", "\u{fffd}\u{fffd}\u{fffd}")]
#[case::jp3(
    "iso2022_jp_3",
    b"\x1b$(O$w.!\x1b$(P!!",
    "\u{304b}\u{309a}\u{fffd}\u{20089}"
)]
#[case::jp2004(
    "iso2022_jp_2004",
    b"\x1b$(Q$w.!/~\x1b$(P!!",
    "\u{304b}\u{309a}\u{4ff1}\u{525d}\u{20089}"
)]
#[case::ext("iso2022_jp_ext", b"\x1b)I!\x1b$D0!", "!\u{4e02}")]
#[case::gb_punctuation("gb2312", b"\xa1\xa4\xa1\xaa", "\u{30fb}\u{2015}")]
#[case::gb_extension("gb2312", b"\x80\x81@", "\u{fffd}\u{fffd}@")]
#[case::gb_retry("gb2312", b"\xff\xc4\xe3", "\u{fffd}\u{4f60}")]
#[case::hz_punctuation("hz", b"~{!$!*~}", "\u{30fb}\u{2015}")]
#[case::hz_retry("hz", b"~{~~}a", "\u{fffd}a")]
#[case::hz_line("hz", b"~{~\n~}", "\u{fffd}\u{fffd}")]
#[case::utf7_pair("utf_7", b"+2D3eAA-", "\u{1f600}")]
#[case::direct_after_shift("utf_7", b"+AOk!z", "\u{e9}!z")]
#[case::isolated_surrogate("utf_7", b"+2AA-", "\u{fffd}")]
#[case::partial_unit("utf_7", b"+A!z", "\u{fffd}z")]
#[case::bad_padding("utf_7", b"+AOl!z", "\u{e9}\u{fffd}z")]
#[case::partial_surrogate("utf_7", b"+2AAA!", "\u{fffd}")]
#[case::surrogate_high_byte("utf_7", b"+2AA\xff", "\u{fffd}")]
#[case::surrogate_eof("utf_7", b"+2AAA", "\u{fffd}")]
#[case::punycode_surrogate("punycode", b"ib9bi0m", "\u{fffd}\u{e000}")]
fn artifact_and_parameter(#[case] codec: &str, #[case] body: &[u8], #[case] expected: &str) {
    assert_eq!(decode_artifact(codec, body).unwrap(), expected);
    let valid = !expected.contains(char::REPLACEMENT_CHARACTER);
    assert_eq!(
        parameter::decode(codec, body).unwrap().as_deref(),
        valid.then_some(expected)
    );
}

#[rstest]
#[case::pending_overflow("iso2022_jp", b"\x1b(abcdefg")]
#[case::revision_overflow("iso2022_jp", b"\x1b&@xxxxxx")]
fn incremental_decode_errors(#[case] codec: &str, #[case] body: &[u8]) {
    assert!(decode_artifact(codec, body).is_err());
    assert_eq!(parameter::decode(codec, body), Ok(None));
}

#[test]
fn roman_ss2_is_fatal_for_strict_parameter_decode() {
    let body = b"\x1b.J\x1bN!";
    assert!(decode_artifact("iso2022_jp_2", body).is_err());
    assert_eq!(
        parameter::decode("iso2022_jp_2", body),
        Err(FatalCodecError)
    );
}

#[rstest]
#[case::jis0208(
    "iso2022_jp",
    b"\x1b$B",
    "e99e7732cc4c5538257738c96115701e0d208e968078cc5a674bd54ce7956a2e"
)]
#[case::jis0212(
    "iso2022_jp_1",
    b"\x1b$(D",
    "28fcbf47fff5c51a1ee557f46699e9824b085da05858127eb410497ec9f0d34e"
)]
#[case::gb2312(
    "iso2022_jp_2",
    b"\x1b$A",
    "834c43362fe1f7d3cdf1f33ecf463a5aef61631a3e53c96493839a5a7ea7eb73"
)]
#[case::ksx1001(
    "iso2022_kr",
    b"\x1b$)C\x0e",
    "83f124a768c2f2b3556d3d4c01ca7b2c08e10e82f57a32549622e6d0e9560ad7"
)]
#[case::jis2000(
    "iso2022_jp_3",
    b"\x1b$(O",
    "2010ea4196e2b599728e56903137e3fa3fd4ededbe99a7bb0865d0d299d660ca"
)]
#[case::jis2004(
    "iso2022_jp_2004",
    b"\x1b$(Q",
    "6bea572982ea69a7d3985ca2bb268a4c79f25521a906ce3daf1631d96529e141"
)]
#[case::plane_two(
    "iso2022_jp_3",
    b"\x1b$(P",
    "eaf3762278d4b33f9bb9f954c58802b0a39bf32f328114499a72009cbbea266a"
)]
fn complete_pair_maps(#[case] codec: &str, #[case] prefix: &[u8], #[case] expected: &str) {
    // Pin HTTPX 0.28.1's UTF-8 output on CPython 3.13 without duplicating the binary tables.
    let mut body = prefix.to_vec();
    let graphics = 0x21_u8..=0x7e_u8;
    body.extend(
        graphics
            .clone()
            .flat_map(|lead| graphics.clone().flat_map(move |trail| [lead, trail])),
    );
    let text = decode_artifact(codec, &body).unwrap();
    assert_eq!(hex::encode(Sha256::digest(text.as_bytes())), expected);
}
