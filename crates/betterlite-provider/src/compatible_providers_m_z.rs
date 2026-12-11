use crate::compatible_providers::Compatible;

impl Compatible {
    pub const EXTENDED_SLUGS: &'static [&'static str] = &[
        "maritalk",
        "nadir",
        "ovhcloud",
        "moonshot",
        "morph",
        "nebius",
        "novita",
        "nscale",
        "v0",
        "wandb",
        "zai",
        "meta_llama",
        "sambanova",
    ];
}

mod tests;
