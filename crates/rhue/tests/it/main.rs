//! The integration tests, one module per feature, all in one binary so they
//! only get linked once. Each module's doc says which milestone it came from.

mod async_hosts;
mod builder_constants;
mod byte_strings;
mod call_then;
mod callbacks;
mod calls;
mod checker;
mod checker_scaling;
mod chunks;
mod classes;
mod clock;
mod coroutines;
mod debug_hooks;
mod definitions;
mod embedding;
mod expression_type;
mod expressions;
mod fast_paths;
mod finally;
mod functions;
#[cfg(feature = "tooling")]
mod half_typed;
mod hot_reload;
mod inlining;
mod instance_paths;
mod lints;
mod metatables;
mod miri;
mod native_budget;
mod old_chunks;
mod operators;
// the editor API is behind the `tooling` feature
#[cfg(feature = "tooling")]
mod editor;
#[cfg(feature = "tooling")]
mod outline;
mod patterns_and_modules;
mod paused_tasks;
mod plain_natives;
mod protected_yields;
mod resume_errors;
mod sandbox;
mod statements;
mod stdlib;
mod table_templates;
mod tables;
mod tasks_and_environments;
mod thread_kills;
mod type_packs;
mod type_properties;
mod vectors;
