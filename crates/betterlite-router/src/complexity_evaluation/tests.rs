#![cfg(test)]

use crate::complexity_evaluation::dataset::{Evaluation, pinned_corpus, run};

mod complexity_evaluation_behaviors;
mod complexity_evaluation_boundaries;

pub(crate) fn pinned() -> Evaluation {
    let corpus = pinned_corpus().unwrap();
    run(&corpus.cases).unwrap()
}
