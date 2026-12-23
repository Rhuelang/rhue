//! What errors call the code running in an environment, and what the host hung
//! on it.
//!
//! A chunk's source carries the name it was compiled under, and one chunk can
//! run in lots of environments. An environment with a name swaps it in wherever
//! a script or the host sees one: error positions, tracebacks, `debug.info`,
//! debug hooks. It's only looked up then, so running code doesn't pay for it.

use std::cell::RefCell;
use std::rc::Rc;

use rhue_common::SourceFile;

use crate::{LuaClosure, TableRef, Vm};

/// An environment's name, shared between the VM and whoever sets it.
#[derive(Debug, Default)]
pub struct EnvName {
    name: RefCell<Option<Rc<str>>>,
    /// The last source it got swapped into, before and after. Mostly there's
    /// just the one, and keeping it keeps its line table.
    renamed: RefCell<Option<(Rc<SourceFile>, Rc<SourceFile>)>>,
}

impl EnvName {
    pub fn get(&self) -> Option<Rc<str>> {
        self.name.borrow().clone()
    }

    /// Errors from here on use `name`, also in code that's already running.
    /// `None` goes back to the names chunks were compiled under.
    pub fn set(&self, name: Option<Rc<str>>) {
        *self.name.borrow_mut() = name;
        *self.renamed.borrow_mut() = None;
    }

    fn apply(&self, source: &Rc<SourceFile>) -> Rc<SourceFile> {
        let Some(name) = self.get() else {
            return source.clone();
        };
        let mut renamed = self.renamed.borrow_mut();
        match &*renamed {
            Some((from, to)) if Rc::ptr_eq(from, source) => to.clone(),
            _ => {
                let to = SourceFile::new(name, source.text.clone());
                *renamed = Some((source.clone(), to.clone()));
                to
            }
        }
    }
}

impl Vm {
    /// Names the environment whose globals are `env` (see
    /// [`load_in`](Self::load_in)), for as long as the table's alive.
    pub fn name_env(&mut self, env: TableRef, name: Rc<EnvName>) {
        self.heap.env_names.insert(env, name);
    }

    /// Hangs a value on the environment whose globals are `env`, replacing what
    /// was there. It's kept for as long as the table's alive and dropped once
    /// a collection finds it isn't. A value that pins the table, or something
    /// that leads to it, keeps both alive.
    pub fn set_env_data(&mut self, env: TableRef, data: Rc<dyn std::any::Any>) {
        self.heap.env_data.insert(env, data);
    }

    /// What [`set_env_data`](Self::set_env_data) hung on `env`.
    pub fn env_data(&self, env: TableRef) -> Option<Rc<dyn std::any::Any>> {
        self.heap.env_data.get(&env).cloned()
    }

    /// The source `c` came from, under the name its environment goes by.
    pub(crate) fn source_of(&self, c: &LuaClosure) -> Rc<SourceFile> {
        match c.env.and_then(|env| self.heap.env_names.get(&env)) {
            Some(name) => name.apply(&c.proto.source),
            None => c.proto.source.clone(),
        }
    }
}
