use std::error::Error;
use std::iter::successors;

fn causes<'a>(error: &'a (dyn Error + 'static)) -> impl Iterator<Item = &'a (dyn Error + 'static)> {
    successors(error.source(), |cause| (*cause).source())
}

pub fn one_line(error: &(dyn Error + 'static)) -> String {
    causes(error).fold(error.to_string(), |line, cause| format!("{line}: {cause}"))
}

pub fn full(error: &(dyn Error + 'static)) -> String {
    let causes: Vec<String> = causes(error).map(ToString::to_string).collect();
    let body = match causes.as_slice() {
        [] => return error.to_string(),
        [only] => format!("    {}", only.replace('\n', "\n    ")),
        many => many
            .iter()
            .enumerate()
            .map(|(n, cause)| format!("{n:>5}: {}", cause.replace('\n', "\n       ")))
            .collect::<Vec<_>>()
            .join("\n"),
    };
    format!("{error}\n\nCaused by:\n{body}")
}

#[cfg(test)]
mod tests {
    use thiserror::Error;

    use super::*;

    #[derive(Debug, Error)]
    enum Failure {
        #[error("locked\nby pid 7")]
        Root,
        #[error("opening meta.db")]
        Open(#[source] Box<Failure>),
        #[error("indexing")]
        Index(#[source] Box<Failure>),
    }

    #[test]
    fn a_report_names_every_cause_under_the_failure() {
        let open = Failure::Open(Box::new(Failure::Root));
        assert_eq!(full(&Failure::Root), "locked\nby pid 7");
        assert_eq!(
            full(&open),
            "opening meta.db\n\nCaused by:\n    locked\n    by pid 7"
        );
        assert_eq!(one_line(&open), "opening meta.db: locked\nby pid 7");
        assert_eq!(
            full(&Failure::Index(Box::new(open))),
            "indexing\n\nCaused by:\n    0: opening meta.db\n    1: locked\n       by pid 7"
        );
    }
}
