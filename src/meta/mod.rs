
#![allow(dead_code)]

pub mod scaffolder;

pub use scaffolder::{
    advance, welcome_prompt, write_scaffold, NewAgentSpec, ScaffolderError, ScaffolderState,
};
