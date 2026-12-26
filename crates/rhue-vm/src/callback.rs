//! Builtins calling the same script function over and over (`table.sort`'s
//! comparator, `string.gsub`'s replacement).
//!
//! [`NativeCtx::call`] sets everything up from nothing. Here the Rust stack
//! gets checked once for the whole builtin, and one frame gets used for every
//! call instead of going in and out of the spares.
//!
//! What a callback can change still gets looked at every time: the function's
//! code (a hot reload swaps it), the debug hook, and the stack.

use crate::{
    Frame, Function, MAX_NATIVE_DEPTH, NativeCtx, NativeError, Rethrown, Rets, Thrown, Value, Vm,
};

/// A function a builtin is about to call a lot, see [`NativeCtx::with_callback`].
pub(crate) struct Callback {
    pub(crate) func: Value,
    /// The last call's frame, `None` until there was one.
    frame: Option<Frame>,
}

impl NativeCtx<'_> {
    /// Runs `body`, which can call `func` through [`callback`](Self::callback).
    /// `func` has to stay rooted, so it's one of the builtin's arguments.
    pub(crate) fn with_callback<T>(
        &mut self,
        func: Value,
        body: impl FnOnce(&mut Self, &mut Callback) -> Result<T, NativeError>,
    ) -> Result<T, NativeError> {
        let mut cb = Callback { func, frame: None };
        // same numbers as `invoke_at`, everything the callbacks nest checks
        // again
        let result = stacker::maybe_grow(128 * 1024, 2 * 1024 * 1024, || body(self, &mut cb));
        if let Some(f) = cb.frame {
            self.vm.frames.keep(f);
        }
        result
    }

    /// Calls it and gives `read` the first result (nil if there's none).
    /// Otherwise the same as [`call`](Self::call).
    // `read` looks at it where it is. a `Value` gets written in pieces, and the
    // CPU has to wait on those to copy it whole
    #[inline(always)]
    pub(crate) fn callback<T>(
        &mut self,
        cb: &mut Callback,
        args: &[Value],
        read: impl Fn(&Value) -> T,
    ) -> Result<T, NativeError> {
        self.park();
        if let Some(result) = self.vm.call_lua_again(cb, args, &read) {
            return result;
        }
        let out = self.call(cb.func, args)?;
        Ok(read(out.first().unwrap_or(&Value::Nil)))
    }
}

impl Vm {
    /// What `invoke` does, for a Lua function called by a native that's parked
    /// its caller. `None` (and nothing happened) if it isn't one, or there's no
    /// room, `invoke` has the error for that.
    // inlined so copying the arguments knows how many there are
    #[inline(always)]
    fn call_lua_again<T>(
        &mut self,
        cb: &mut Callback,
        args: &[Value],
        read: impl Fn(&Value) -> T,
    ) -> Option<Result<T, NativeError>> {
        let Value::Function(callee) = cb.func else {
            return None;
        };
        let Function::Lua(cl) = self.heap.function(callee) else {
            return None;
        };
        if self.depth > MAX_NATIVE_DEPTH {
            return None;
        }
        let f = match &mut cb.frame {
            Some(f) => {
                f.reuse(callee, cl);
                f
            }
            none => none.insert(self.frames.take(callee, cl)),
        };
        let slot = self.stack_top;
        if !self.ensure_stack(slot + 1 + args.len()) {
            return None;
        }
        self.stack[slot] = Value::Function(callee);
        self.stack[slot + 1..slot + 1 + args.len()].copy_from_slice(args);
        if self.frame_setup(f, slot, args.len(), 1).is_err() {
            self.stack_top = slot;
            return None;
        }
        f.start(slot, None);

        self.depth += 1;
        let boundary = std::mem::replace(&mut self.boundary, self.frames.len());
        let mut top = 0;
        let out = self.dispatch_callback(f, &mut top);
        let result = if let Ok(Some(values)) = &out {
            f.reset();
            Ok(read(values.first().unwrap_or(&Value::Nil)))
        } else {
            // a debug hook, or an error (which a `pcall` in there might catch)
            self.finish_run(cb, top, out).map(|v| read(&v))
        };
        self.boundary = boundary;
        self.depth -= 1;
        self.stack_top = slot;
        Some(result)
    }

    /// The rest of a call that didn't just run and return.
    #[cold]
    #[inline(never)]
    fn finish_run(
        &mut self,
        cb: &mut Callback,
        mut top: usize,
        stopped: Result<Option<Rets>, Thrown>,
    ) -> Result<Value, NativeError> {
        let rethrow = |t| NativeError::Rethrow(Box::new(Rethrown(t)));
        // `run` keeps it in the spares when it's done
        let mut f = cb.frame.take().expect("the frame that was running");
        if let Err(thrown) = stopped {
            // a coroutine only yields from the depth it got resumed at, and
            // there's a native in between
            debug_assert!(!thrown.yielding(), "a yield out of a builtin's callback");
            self.raised(&mut f, &mut top, thrown).map_err(rethrow)?;
        }
        let values = self.run(f, top).map_err(rethrow)?;
        Ok(values.first().copied().unwrap_or(Value::Nil))
    }
}
