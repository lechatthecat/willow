//! Diagnostic text helpers for the type checker (extracted from `mod.rs`):
//! "did you mean" suggestions (edit distance).

pub(super) fn suggest_similar_name<'a, S: AsRef<str> + 'a>(
    target: &str,
    candidates: impl Iterator<Item = &'a S>,
) -> Option<String> {
    if target.len() > 128 {
        return None;
    }
    let max_distance = if target.len() <= 4 { 1 } else { 2 };
    candidates
        .take(256)
        .map(AsRef::as_ref)
        .filter(|candidate| candidate.len() <= 128)
        .map(|candidate| {
            (
                if target == candidate {
                    0
                } else if target.len().min(candidate.len()) >= 3
                    && target.bytes().filter(|b| *b == b'_').count()
                        == candidate.bytes().filter(|b| *b == b'_').count()
                    && (target.starts_with(candidate) || candidate.starts_with(target))
                {
                    1
                } else {
                    levenshtein(target, candidate)
                },
                candidate,
            )
        })
        .filter(|(distance, _)| *distance <= max_distance)
        .min_by_key(|(distance, candidate)| (*distance, candidate.len()))
        .map(|(_, candidate)| candidate.to_owned())
}

pub(super) fn levenshtein(a: &str, b: &str) -> usize {
    let b_chars = b.chars().collect::<Vec<_>>();
    let mut prev = (0..=b_chars.len()).collect::<Vec<_>>();
    let mut curr = vec![0; b_chars.len() + 1];

    for (i, ca) in a.chars().enumerate() {
        curr[0] = i + 1;
        for (j, cb) in b_chars.iter().enumerate() {
            #[cfg(test)]
            EDIT_CELLS.with(|cells| cells.set(cells.get() + 1));
            let cost = usize::from(ca != *cb);
            curr[j + 1] = (curr[j] + 1).min(prev[j + 1] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    prev[b_chars.len()]
}

#[cfg(test)]
thread_local! {
    pub(super) static EDIT_CELLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Shared, bounded error-path help. The caller supplies only receiver members.
pub(super) fn member_help<'a>(target: &str, names: impl Iterator<Item = &'a str>) -> String {
    let mut names: Vec<_> = names.take(256).filter(|n| n.len() <= 128).collect();
    names.sort_unstable();
    names.dedup();
    if let Some(near) = suggest_similar_name(target, names.iter()) {
        format!("did you mean `{near}`?")
    } else if names.is_empty() {
        "see the receiver type's API documentation for available members".into()
    } else {
        format!(
            "available members: {}",
            names.into_iter().take(6).collect::<Vec<_>>().join(", ")
        )
    }
}

pub(super) fn builtin_member_help(target: &str, ty: &crate::parser::ast::Type) -> String {
    use crate::semantic::intrinsics::MethodName;
    member_help(
        target,
        MethodName::SUGGESTION_NAMES.iter().copied().filter(|n| {
            let method = MethodName::classify(n);
            !method.is_abi_storage() && method.replacement().is_none() && method.has_method_on(ty)
        }),
    )
}
