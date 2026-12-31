use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tonic_build::configure()
        .build_server(false)
        .build_transport(false)
        .compile_protos(
            &["../spora-wincore/proto/spora.proto"],
            &["../spora-wincore/proto"],
        )?;
    let lang = write_catalogs()?;
    // The .slint texts, translated from those catalogs (looked up by the
    // English alone: no context, so that src/i18n.rs shares them).
    slint_build::compile_with_config(
        "ui/app.slint",
        slint_build::CompilerConfiguration::new()
            .with_bundled_translations(lang)
            .with_default_translation_context(slint_build::DefaultTranslationContext::None),
    )?;

    // The application icon (the spore mark, square, centered on its circle)
    // for Explorer, the taskbar and shortcuts, plus the version resource
    // winresource fills from the workspace version. Only meaningful in a
    // Windows build; the gnu target needs `x86_64-w64-mingw32-windres` on PATH.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=../assets/spora.ico");
        winresource::WindowsResource::new()
            .set_icon("../assets/spora.ico")
            .set("ProductName", "Spora")
            .set("FileDescription", "Spora")
            .set(
                "LegalCopyright",
                "Copyright (C) 2026 The Spora authors. GPL-3.0.",
            )
            .compile()?;
    }
    Ok(())
}

/// The catalogs of lang/, made ready to draw (`drawable`), twice: as a table
/// for src/i18n.rs (`tr`), and as catalogs for Slint, whose folder it returns.
fn write_catalogs() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let out_dir = PathBuf::from(std::env::var("OUT_DIR")?);
    let slint_dir = out_dir.join("lang");
    // Without the languages of an earlier build.
    if slint_dir.exists() {
        std::fs::remove_dir_all(&slint_dir)?;
    }
    // The folder itself for a language added, each file for its texts.
    println!("cargo:rerun-if-changed=lang");
    let mut languages: Vec<String> = std::fs::read_dir("lang")?
        .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()?;
    languages.sort();
    let mut table = String::from("static CATALOGS: &[Catalog] = &[\n");
    for lang in languages {
        let path = format!("{lang}/LC_MESSAGES/spora-winui.po");
        println!("cargo:rerun-if-changed=lang/{path}");
        // The parser Slint reads them with.
        let catalog = rspolib::pofile(format!("lang/{path}").as_str())
            .map_err(|e| format!("lang/{path}: {e}"))?;
        let mut texts: Vec<(String, String)> = catalog
            .entries
            .into_iter()
            .map(|e| (e.msgid, drawable(&e.msgstr.unwrap_or_default())))
            .collect();
        texts.sort();
        if let Some(w) = texts.windows(2).find(|w| w[0].0 == w[1].0) {
            return Err(format!("lang/{path}: {:?} is there twice", w[0].0).into());
        }
        table += &format!("    ({lang:?}, &{texts:?}),\n");

        let quoted = |s: &str| {
            let s = s.replace('\\', "\\\\").replace('"', "\\\"");
            format!("\"{}\"", s.replace('\n', "\\n"))
        };
        let mut po = format!("msgid \"\"\nmsgstr \"Language: {lang}\\n\"\n");
        for (id, text) in &texts {
            po += &format!("\nmsgid {}\nmsgstr {}\n", quoted(id), quoted(text));
        }
        let to = slint_dir.join(path);
        std::fs::create_dir_all(to.parent().unwrap())?;
        std::fs::write(to, po)?;
    }
    table += "];\n";
    std::fs::write(out_dir.join("catalogs.rs"), table)?;
    Ok(slint_dir)
}

/// An Arabic `text` with an invisible U+200F before each word and after each
/// isolate. parley 0.7, which lays out Slint's lines, takes a word that
/// starts with a ligature (لا) or a vowel mark (تُ) apart where a line or a
/// run begins with it: its first letter stays on the line before, and what
/// follows shifts out of the box. The mark takes that place.
fn drawable(text: &str) -> String {
    const MARK: char = '\u{200f}';
    let mut out = String::with_capacity(text.len());
    let mut before_word = true;
    for c in text.chars() {
        if before_word && ('\u{600}'..='\u{6ff}').contains(&c) {
            out.push(MARK);
        }
        out.push(c);
        if c == '\u{2069}' {
            out.push(MARK);
        }
        before_word = c == ' ';
    }
    out
}
