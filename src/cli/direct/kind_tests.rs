use super::*;

#[test]
fn direct_kind_accepts_every_symbol_kind() {
    for kind in SYMBOL_KINDS {
        for inline in [false, true] {
            let mut args = vec!["effects".to_owned(), "main::parallel".to_owned()];
            if inline {
                args.push(format!("--kind={kind}"));
            } else {
                args.extend(["--kind".to_owned(), (*kind).to_owned()]);
            }
            let options = Options::parse(&args).unwrap();
            assert_eq!(
                options.filter.kind.as_ref().map(SymbolKind::as_str),
                Some(*kind)
            );
        }
    }
}
