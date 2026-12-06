//! Stage 7: what the mirror does about the files it could not mirror (解析基盤 回答 15).
//! - a file that reads both as CP932 and as EUC-JP is mirrored by an estimate, and says so;
//! - an override that does not fit the bytes is not mirrored, and says which readings fit;
//! - a broken ISO-2022-JP file is read line by line (its lines stay);
//! - a file held open is tried again in the same sync, and the holder is named;
//! - a binary file is binary, not undecided.

use std::fs;
use std::path::Path;

use mixenc::config::ReadAs;
use mixenc::index::{FileState, Problem};
use mixenc::judge::{self, Encoding};
use mixenc::mirror::{self, Outcome, Root};

fn euc(s: &str) -> Vec<u8> {
    encoding_rs::EUC_JP.encode(s).0.into_owned()
}

fn sjis(s: &str) -> Vec<u8> {
    let (bytes, _, unmappable) = encoding_rs::SHIFT_JIS.encode(s);
    assert!(!unmappable, "{s}");
    bytes.into_owned()
}

struct Sample {
    _tmp: tempfile::TempDir,
    root: Root,
}

impl Sample {
    fn new() -> Sample {
        let tmp = tempfile::tempdir().unwrap();
        let base = mixenc::paths::canonical(tmp.path());
        let root = Root { source: base.join("src"), mirror: base.join("mirror") };
        fs::create_dir_all(&root.source).unwrap();
        Sample { _tmp: tmp, root }
    }

    fn write(&self, rel: &str, bytes: &[u8]) {
        let path = self.root.source.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn sync(&self, overrides: &[(&str, ReadAs)]) -> Outcome {
        let mut files = Vec::new();
        collect(&self.root.source, &self.root.source, &mut files);
        let overrides: Vec<(std::path::PathBuf, ReadAs)> =
            overrides.iter().map(|(rel, read_as)| (self.root.source.join(rel), *read_as)).collect();
        let read_as = move |path: &Path| {
            overrides
                .iter()
                .find(|(p, _)| mixenc::paths::key(&p.to_string_lossy()) == mixenc::paths::key(&path.to_string_lossy()))
                .map(|(_, r)| *r)
        };
        mirror::sync(&self.root, files, &read_as).unwrap()
    }

    fn state(&self, rel: &str) -> FileState {
        mirror::file_state(&self.root, rel).unwrap_or_else(|| panic!("no state for {rel}"))
    }

    fn mirror(&self, rel: &str) -> Option<String> {
        fs::read(self.root.mirror.join(rel)).ok().map(|bytes| String::from_utf8(bytes).unwrap())
    }
}

fn collect(base: &Path, dir: &Path, out: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect(base, &path, out);
        } else {
            out.push(path.strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/"));
        }
    }
}

/// The first text whose EUC-JP bytes are judged ambiguous between CP932 and EUC-JP.
fn ambiguous_euc(candidates: &[&str]) -> (String, Vec<u8>) {
    for text in candidates {
        let bytes = euc(text);
        if judge::judge(&bytes) == Encoding::AmbiguousCp932EucJp {
            return (text.to_string(), bytes);
        }
    }
    panic!("no candidate is ambiguous: {candidates:?}");
}

const PROSE: [&str; 6] = [
    "// 値を返す\nint a;\n",
    "// これは設定です\nint a;\n",
    "// 初期化する\nint a;\n",
    "// 値を読む\nint a;\n",
    "// 名前を付ける\nint a;\n",
    "// 終了する\nint a;\n",
];

#[test]
fn an_ambiguous_euc_jp_sentence_is_mirrored_as_euc_jp_and_marked_estimated() {
    let sample = Sample::new();
    let (text, bytes) = ambiguous_euc(&PROSE);
    sample.write("a/prose.cpp", &bytes);
    let outcome = sample.sync(&[]);
    assert!(outcome.not_mirrored.is_empty(), "{:?}", outcome.not_mirrored);
    let state = sample.state("a/prose.cpp");
    assert_eq!(state.judged, Encoding::AmbiguousCp932EucJp);
    assert_eq!(state.read_as, Some(Encoding::AmbiguousCp932EucJp), "estimated: read as the judgement");
    assert_eq!(state.guess, Some(Encoding::EucJp));
    assert_eq!(sample.mirror("a/prose.cpp").as_deref(), Some(text.as_str()));
}

#[test]
fn half_width_katakana_cp932_is_mirrored_as_cp932() {
    let words = ["ｼｮｷｶ", "ﾂｳｼﾝ", "ｾｯﾃｲ", "ﾃｲｼ", "ｶｲｼ"];
    let mut found = None;
    'outer: for a in words {
        for b in words {
            for c in words {
                let text = format!("// {a}{b}{c}\nint hankaku;\n");
                let bytes = sjis(&text);
                if judge::judge(&bytes) == Encoding::AmbiguousCp932EucJp {
                    found = Some((text, bytes));
                    break 'outer;
                }
            }
        }
    }
    let (text, bytes) = found.expect("an ambiguous half-width katakana sample");
    let sample = Sample::new();
    sample.write("b/hankaku.cpp", &bytes);
    let outcome = sample.sync(&[]);
    assert!(outcome.not_mirrored.is_empty(), "{:?}", outcome.not_mirrored);
    let state = sample.state("b/hankaku.cpp");
    assert_eq!(state.guess, Some(Encoding::Cp932));
    assert_eq!(sample.mirror("b/hankaku.cpp").as_deref(), Some(text.as_str()));
}

#[test]
fn an_undecidable_file_follows_its_folder() {
    // Full-width katakana only: the EUC-JP reading has kana but no hiragana, the CP932 reading
    // is half-width characters that are not words. Neither reading tells.
    let (text, bytes) = ambiguous_euc(&["// カタカナ\nint k;\n", "// テスト\nint k;\n", "// データ\nint k;\n"]);
    assert_eq!(judge::estimate_cp932_eucjp(&bytes), None);
    let sample = Sample::new();
    // A folder of EUC-JP files (certain: not valid CP932).
    let certain = (["// 初期化する\nint e1;\n", "// 読み込む\nint e2;\n", "// 時間を計る\nint e3;\n"])
        .into_iter()
        .map(euc)
        .filter(|b| judge::judge(b) == Encoding::EucJp)
        .collect::<Vec<_>>();
    assert!(certain.len() >= 2, "need two certain EUC-JP samples");
    for (i, b) in certain.iter().enumerate() {
        sample.write(&format!("euc/e{i}.cpp"), b);
    }
    sample.write("euc/u.cpp", &bytes);
    // A folder of CP932 files.
    sample.write("sjis/s1.cpp", &sjis("// 表示する\nint s1;\n"));
    sample.write("sjis/s2.cpp", &sjis("// 設定する\nint s2;\n"));
    sample.write("sjis/u.cpp", &bytes);
    // Alone: CP932, which is how MSVC reads a file without a BOM on Japanese Windows.
    sample.write("alone/u.cpp", &bytes);
    let outcome = sample.sync(&[]);
    assert!(outcome.not_mirrored.is_empty(), "{:?}", outcome.not_mirrored);
    assert_eq!(sample.state("euc/u.cpp").guess, Some(Encoding::EucJp));
    assert_eq!(sample.mirror("euc/u.cpp").as_deref(), Some(text.as_str()));
    assert_eq!(sample.state("sjis/u.cpp").guess, Some(Encoding::Cp932));
    assert_eq!(sample.state("alone/u.cpp").guess, Some(Encoding::Cp932));
    // The next sync keeps the estimates (nothing changed).
    let again = sample.sync(&[]);
    assert_eq!(again.written, 0);
    assert_eq!(sample.state("euc/u.cpp").guess, Some(Encoding::EucJp));
}

#[test]
fn a_person_decides_an_estimated_file_with_an_override() {
    let sample = Sample::new();
    let (_, bytes) = ambiguous_euc(&PROSE);
    sample.write("a/prose.cpp", &bytes);
    sample.sync(&[("a/prose.cpp", ReadAs::Encoding(Encoding::Cp932))]);
    let state = sample.state("a/prose.cpp");
    assert_eq!(state.read_as, Some(Encoding::Cp932));
    assert_eq!(state.guess, None);
}

#[test]
fn a_wrong_override_is_not_mirrored_and_says_what_fits() {
    let sample = Sample::new();
    // `// 表` ends with the CP932 pair 95 5C: read as UTF-8 it would become `�\` and splice.
    let original = b"// \x95\x5C\r\nint hidden(int);\r\n";
    sample.write("c/trap.cpp", original);
    let outcome = sample.sync(&[("c/trap.cpp", ReadAs::Encoding(Encoding::Utf8))]);
    let state = sample.state("c/trap.cpp");
    match &state.problem {
        Some(Problem::OverrideMismatch(detail)) => {
            assert!(detail.contains("utf8"), "{detail}");
            assert!(detail.contains("cp932"), "{detail}");
        }
        other => panic!("expected an override mismatch, got {other:?}"),
    }
    assert!(sample.mirror("c/trap.cpp").is_none());
    assert_eq!(outcome.not_mirrored.len(), 1);
    // The right override mirrors it.
    sample.sync(&[("c/trap.cpp", ReadAs::Encoding(Encoding::Cp932))]);
    assert_eq!(sample.mirror("c/trap.cpp").as_deref(), Some("// 表\r\nint hidden(int);\r\n"));
}

#[test]
fn a_broken_iso_2022_jp_file_keeps_its_lines() {
    let sample = Sample::new();
    // Line 1 shifts into JIS X 0208 and never shifts back; line 3 breaks off a character.
    let original = b"// \x1b$B$3$s\nint x;\n// \x1b$B$\x1b(B ok\n";
    assert_eq!(judge::judge(original), Encoding::Broken);
    sample.write("d/iso.cpp", original);
    let outcome = sample.sync(&[]);
    assert!(outcome.not_mirrored.is_empty(), "{:?}", outcome.not_mirrored);
    assert_eq!(sample.mirror("d/iso.cpp").as_deref(), Some("// こん\nint x;\n// \u{FFFD} ok\n"));
}

#[test]
fn a_file_held_open_is_tried_again_and_its_holder_named() {
    use std::os::windows::fs::OpenOptionsExt;
    let sample = Sample::new();
    sample.write("e/held.cpp", b"int held;\n");
    let path = sample.root.source.join("e/held.cpp");
    let held = fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
    let outcome = sample.sync(&[]);
    assert_eq!(outcome.not_mirrored.len(), 1);
    match &sample.state("e/held.cpp").problem {
        Some(Problem::Unreadable(detail)) => {
            assert!(detail.starts_with("in use"), "{detail}");
            assert!(detail.contains(&format!("({})", std::process::id())), "{detail}");
        }
        other => panic!("expected unreadable, got {other:?}"),
    }
    // Released while the sync waits: mirrored in the same sync.
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(150));
        drop(held);
    });
    let outcome = sample.sync(&[]);
    release.join().unwrap();
    assert!(outcome.not_mirrored.is_empty(), "{:?}", outcome.not_mirrored);
    assert_eq!(sample.mirror("e/held.cpp").as_deref(), Some("int held;\n"));
}

#[test]
fn a_binary_file_is_binary_not_undecided() {
    let sample = Sample::new();
    sample.write("f/image.bin", b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x01");
    sample.sync(&[]);
    assert_eq!(sample.state("f/image.bin").problem, Some(Problem::Binary));
}
