//! Separate sets of globals for scripts sharing an engine.
//!
//! A script run in an [`Environment`] reads and writes globals in the
//! environment's own table. A read that finds nothing there falls back to the
//! engine's globals, so the standard library and everything the host registered
//! are still visible, but every global the script assigns stays in its
//! environment. Functions it defines keep using that environment wherever they
//! get called from. Type checking does the same, a chunk gets checked against
//! the engine's globals plus the ones its own environment defined, not anyone
//! else's.
//!
//! Random numbers are separate too. `math.randomseed` is for the environment
//! that calls it, and a new one gets its first seed from the engine's.

use std::any::Any;
use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;

use crate::modules;
use crate::{Context, Engine, Error, Function, ScriptError, Table, Task, Value};

/// What an environment's clones share. The VM holds one too, for as long as the
/// globals table is alive, so it can't have a handle to that table in it.
#[derive(Default)]
pub(crate) struct Shared {
    /// The globals chunks run here have defined, as the checker sees them.
    types: RefCell<Vec<(Rc<str>, rhue_types::Type)>>,
    /// Whatever the host hung on it ([`Environment::set_data`]).
    data: RefCell<Option<Rc<dyn Any>>>,
    /// What errors call the code in it ([`Environment::set_name`]).
    name: Rc<rhue_vm::EnvName>,
}

/// A separate set of globals (see the module docs). Cheap to clone, and clones
/// share the same globals.
#[derive(Clone)]
pub struct Environment {
    table: Table,
    shared: Rc<Shared>,
}

impl fmt::Debug for Environment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Environment")
            .field("table", &self.table)
            .finish_non_exhaustive()
    }
}

impl PartialEq for Environment {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.shared, &other.shared)
    }
}

impl Environment {
    /// The table holding the environment's own globals. Set entries in it
    /// (through a [`Context`](crate::Context)) to give scripts run here globals
    /// nobody else sees.
    pub fn globals(&self) -> &Table {
        &self.table
    }

    /// What errors call code running here, instead of the name its chunk was
    /// compiled under. So copies of a script can share one chunk and still
    /// each get blamed for their own errors.
    ///
    /// It's for everything running in the environment, functions it made
    /// included, and everywhere a chunk's name shows up at runtime: an error's
    /// position, tracebacks, `debug.info`, debug hooks. Setting it again
    /// renames what's already running too. Syntax and type errors have the name
    /// [`compile_in`](crate::Engine::compile_in) got.
    ///
    /// ```
    /// let mut engine = rhue::Engine::new();
    /// let chunk = engine.compile("Door", "error('stuck')").unwrap();
    /// for name in ["Door", "Door2"] {
    ///     let env = engine.create_environment();
    ///     env.set_name(name);
    ///     let e = engine.spawn_chunk_in(&env, &chunk).err().unwrap();
    ///     assert_eq!(e.traceback()[0].source, name);
    /// }
    /// ```
    pub fn set_name(&self, name: impl Into<Rc<str>>) {
        self.shared.name.set(Some(name.into()));
    }

    /// What [`set_name`](Self::set_name) called it.
    pub fn name(&self) -> Option<Rc<str>> {
        self.shared.name.get()
    }

    /// Hangs `data` on the environment (which script or plugin it belongs
    /// to, its permissions), replacing what was there. Every clone sees it,
    /// and a native finds it through
    /// [`Context::caller_environment`](crate::Context::caller_environment).
    ///
    /// It stays for as long as anything uses the environment, not just this
    /// handle. A function defined in it still finds the data after the host
    /// dropped every `Environment`. Once nothing does, the next collection
    /// drops it.
    ///
    /// Careful with data that holds a [`Value`] or an `Environment` leading
    /// back to this same environment (one of its functions, say). They keep
    /// each other alive, so neither gets freed until you replace the data,
    /// `env.set_data(())` will do.
    pub fn set_data<T: Any>(&self, data: T) {
        *self.shared.data.borrow_mut() = Some(Rc::new(data));
    }

    /// What [`set_data`](Self::set_data) hung on it, if it's a `T`.
    pub fn data<T: Any>(&self) -> Option<Rc<T>> {
        self.shared.data.borrow().clone()?.downcast().ok()
    }
}

/// The environment whose globals are `table`.
pub(crate) fn find(cx: &mut Context<'_>, table: rhue_vm::TableRef) -> Option<Environment> {
    let shared = cx.vm().env_data(table)?.downcast().ok()?;
    let Value::Table(table) = cx.lift(rhue_vm::Value::Table(table)) else {
        unreachable!("lifting a table gives a table")
    };
    Some(Environment { table, shared })
}

impl Context<'_> {
    /// [`Engine::create_environment`], from inside a native.
    pub fn create_environment(&mut self) -> Environment {
        let env = Environment {
            table: self.new_table(),
            shared: Rc::default(),
        };
        let table = self.table_ref_of(&env.table);
        self.vm().name_env(table, env.shared.name.clone());
        self.vm().set_env_data(table, env.shared.clone());
        self.vm().seed_env(table);
        env
    }

    /// [`Engine::compile_in`], from inside a native. Nothing runs, so it works
    /// while a script is waiting on the native. Compiling doesn't count
    /// towards the instruction limit, a native that lets scripts ask for it
    /// should [`charge`](Self::charge) for it.
    pub fn compile_in(
        &mut self,
        env: &Environment,
        name: &str,
        source: &str,
    ) -> Result<crate::Chunk, Error> {
        let vm = self.vm();
        // the checker sees the engine's script globals with this environment's
        // on top (reads fall back to the engine's), and whatever the chunk
        // defines gets recorded as this environment's only
        let own = env.shared.types.borrow().clone();
        let shared = crate::type_env(vm).swap_script_globals(Vec::new());
        let layered = shared.iter().cloned().chain(own).collect();
        crate::type_env(vm).swap_script_globals(layered);
        let result = modules::compile_typed(vm, name, source);
        crate::type_env(vm).swap_script_globals(shared);
        let compiled = result?;
        let mut types = env.shared.types.borrow_mut();
        for (n, t) in compiled.globals {
            match types.iter_mut().find(|(m, _)| *m == n) {
                Some(slot) => slot.1 = t,
                None => types.push((n, t)),
            }
        }
        Ok(crate::Chunk(compiled.proto))
    }

    /// A compiled chunk as a function that uses `env`'s globals, without
    /// running it. Calling it runs the chunk, with the arguments as its `...`.
    /// Every `load_in` gives a new function, and a chunk isn't tied to the
    /// environment it was compiled in.
    ///
    /// With [`compile_in`](Self::compile_in) that's enough for a host's own
    /// `require`. Return the function through
    /// [`ScriptError::call_then`](crate::ScriptError::call_then) and the
    /// module can pause too.
    ///
    /// ```
    /// # use rhue::{Context, Engine, ScriptError, Value};
    /// let mut engine = Engine::new();
    /// engine.register("require", |cx: &mut Context<'_>, name: String| -> Result<Value, ScriptError> {
    ///     let env = cx.create_environment();
    ///     cx.set(env.globals(), "script", name.as_str())?;
    ///     let chunk = cx
    ///         .compile_in(&env, &name, "return 'hi from ' .. script")
    ///         .map_err(|e| ScriptError::new(format!("{}: {e}", e.location())))?;
    ///     let module = cx.load_in(&env, &chunk)?;
    ///     Err(ScriptError::call_then(&module, vec![], |_cx, results| {
    ///         results.into_iter().next().unwrap_or(Value::Nil)
    ///     }))
    /// });
    /// let hi: String = engine.eval_as("return require('gun')").unwrap();
    /// assert_eq!(hi, "hi from gun");
    /// ```
    pub fn load_in(
        &mut self,
        env: &Environment,
        chunk: &crate::Chunk,
    ) -> Result<Function, ScriptError> {
        crate::verify(&chunk.0).map_err(|e| ScriptError::new(e.to_string()))?;
        let table = self.table_ref_of(&env.table);
        let f = self.vm().load_in(&chunk.0, table);
        let Value::Function(f) = self.lift(f) else {
            unreachable!("loading a chunk gives a function")
        };
        Ok(f)
    }
}

impl Engine {
    /// A new, empty environment.
    pub fn create_environment(&mut self) -> Environment {
        self.context().create_environment()
    }

    /// Compiles a chunk to run in `env`, type-checked against the engine's
    /// globals and `env`'s own (see [`run_in`](Self::run_in)). Natives have
    /// [`Context::compile_in`].
    pub fn compile_in(
        &mut self,
        env: &Environment,
        name: &str,
        source: &str,
    ) -> Result<crate::Chunk, Error> {
        self.context().compile_in(env, name, source)
    }

    /// Runs a compiled chunk in `env`.
    pub fn run_in(&mut self, env: &Environment, chunk: &crate::Chunk) -> Result<Vec<Value>, Error> {
        let proto = &chunk.0;
        crate::verify(proto)?;
        let table = self.context().table_ref_of(&env.table);
        let values = self
            .vm
            .execute_in(proto, table)
            .map_err(|e| Error::from_runtime(&e))?;
        let mut cx = self.context();
        Ok(values.into_iter().map(|v| cx.lift(v)).collect())
    }

    /// Compiles and runs `source` in `env`.
    pub fn eval_in(&mut self, env: &Environment, source: &str) -> Result<Vec<Value>, Error> {
        let proto = self.compile_in(env, "<eval>", source)?;
        self.run_in(env, &proto)
    }

    /// [`spawn`](Self::spawn), in `env`.
    pub fn spawn_in(&mut self, env: &Environment, name: &str, source: &str) -> Result<Task, Error> {
        let chunk = self.compile_in(env, name, source)?;
        self.spawn_chunk_in(env, &chunk)
    }

    /// Runs a compiled chunk as a task in `env`, until it first yields or
    /// finishes. Compile once and spawn it as often as you like: each task
    /// gets its own thread, and a chunk isn't tied to the environment it was
    /// compiled in, so one script can run in many. The checker only knows the
    /// globals it defines in the environment [`compile_in`](Self::compile_in)
    /// compiled it for.
    pub fn spawn_chunk_in(
        &mut self,
        env: &Environment,
        chunk: &crate::Chunk,
    ) -> Result<Task, Error> {
        crate::verify(&chunk.0)?;
        let f = self
            .context()
            .load_in(env, chunk)
            .map_err(Error::from_script)?;
        self.spawn_function(&f, Vec::new())
    }
}
