//! A host whose classes come from data instead of Rust types. Every object is
//! the same handle into the host's own world, and the class tree is a table the
//! host already had. docs/reflection-hosts.md walks through it.
//!
//! Run with `cargo run -p rhue --example reflection`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use rhue::{Class, Context, Engine, Function, ScriptError, Value};

// ─ The Host ──────────────────────────────────────────────────────────────────
// what a reflection-driven engine already has before any scripting: objects in
// a tree, property values of a few kinds, and class data

#[derive(Clone, Debug)]
enum Prop {
    Bool(bool),
    Num(f64),
    Str(String),
}

struct Object {
    class: &'static str,
    name: String,
    parent: Option<u64>,
    props: HashMap<&'static str, Prop>,
    touched: Vec<Function>, // handlers scripts connected
}

#[derive(Default)]
struct World {
    objects: HashMap<u64, Object>,
    next_id: u64,
}

impl World {
    fn add(&mut self, class: &'static str, name: &str, parent: Option<u64>) -> u64 {
        self.next_id += 1;
        let props = CLASSES
            .iter()
            .filter(|c| is_a(class, c.name))
            .flat_map(|c| c.props)
            .map(|p| (p.name, p.default.clone()))
            .collect();
        let object = Object {
            class,
            name: name.into(),
            parent,
            props,
            touched: Vec::new(),
        };
        self.objects.insert(self.next_id, object);
        self.next_id
    }

    fn child(&self, parent: u64, name: &str) -> Option<u64> {
        let mut ids: Vec<_> = self.objects.keys().copied().collect();
        ids.sort();
        ids.into_iter().find(|id| {
            let o = &self.objects[id];
            o.parent == Some(parent) && o.name == name
        })
    }
}

struct PropInfo {
    name: &'static str,
    ty: &'static str, // the script type, as the checker writes it
    writable: bool,
    default: Prop,
}

struct ClassInfo {
    name: &'static str,
    parent: Option<&'static str>,
    props: &'static [PropInfo],
}

// parents before children
const CLASSES: &[ClassInfo] = &[
    ClassInfo {
        name: "Node",
        parent: None,
        props: &[],
    },
    ClassInfo {
        name: "Folder",
        parent: Some("Node"),
        props: &[],
    },
    ClassInfo {
        name: "Shape",
        parent: Some("Node"),
        props: &[
            PropInfo {
                name: "Anchored",
                ty: "boolean",
                writable: true,
                default: Prop::Bool(false),
            },
            PropInfo {
                name: "Transparency",
                ty: "number",
                writable: true,
                default: Prop::Num(0.0),
            },
            PropInfo {
                name: "Material",
                ty: "string",
                writable: false,
                default: Prop::Str(String::new()),
            },
        ],
    },
];

fn is_a(class: &str, ancestor: &str) -> bool {
    let mut at = Some(class);
    while let Some(name) = at {
        if name == ancestor {
            return true;
        }
        at = CLASSES
            .iter()
            .find(|c| c.name == name)
            .and_then(|c| c.parent);
    }
    false
}

// ─ Handles ───────────────────────────────────────────────────────────────────

/// What scripts hold: an id into the world. Every class uses it.
#[derive(Clone)]
struct Handle {
    world: Rc<RefCell<World>>,
    id: u64,
}

impl Handle {
    fn get(&self, prop: &str) -> Value {
        match self.world.borrow().objects[&self.id].props.get(prop) {
            Some(Prop::Bool(b)) => Value::Bool(*b),
            Some(Prop::Num(n)) => Value::Number(*n),
            Some(Prop::Str(s)) => Value::from(s.as_str()),
            None => Value::Nil,
        }
    }

    fn set(&self, prop: &'static str, v: Value) -> Result<(), ScriptError> {
        // the checker only covers strict scripts, so check the kind here too
        let p = match v {
            Value::Bool(b) => Prop::Bool(b),
            Value::Number(n) => Prop::Num(n),
            Value::String(s) => Prop::Str(s.to_string()),
            other => {
                return Err(ScriptError::new(format!(
                    "can't set {prop} to a {}",
                    other.type_name()
                )));
            }
        };
        let mut world = self.world.borrow_mut();
        world
            .objects
            .get_mut(&self.id)
            .unwrap()
            .props
            .insert(prop, p);
        Ok(())
    }
}

/// Classes by name, filled in as they get registered.
type Classes = Rc<RefCell<HashMap<&'static str, Class<Handle>>>>;

/// The script object for `id`, the same one every time while scripts hold it.
fn object(cx: &mut Context<'_>, classes: &Classes, world: &Rc<RefCell<World>>, id: u64) -> Value {
    let class = classes.borrow()[world.borrow().objects[&id].class].clone();
    cx.object(&class, id, || Handle {
        world: world.clone(),
        id,
    })
}

// ─ Registering ───────────────────────────────────────────────────────────────

fn register(engine: &mut Engine, world: &Rc<RefCell<World>>) -> Result<Classes, rhue::Error> {
    let classes: Classes = Rc::default();

    // one loop over the class data, no closure per class written by hand
    for info in CLASSES {
        let mut class = engine.define_class::<Handle>(info.name);
        if let Some(parent) = info.parent {
            class.parent(&classes.borrow()[parent]);
        }
        for prop in info.props {
            let name = prop.name;
            class.getter_dyn(name, prop.ty, move |_, h| Ok(h.get(name)))?;
            if prop.writable {
                class.setter_dyn(name, prop.ty, move |_, h, v| h.set(name, v))?;
            }
        }
        let class = class.finish();
        classes.borrow_mut().insert(info.name, class);
    }

    // members every object has go on the root, and the classes under it get them
    let node = classes.borrow()["Node"].clone();
    let mut root = engine.extend_class(&node);
    root.getter("ClassName", |h: &Handle| {
        h.world.borrow().objects[&h.id].class.to_string()
    })
    .property(
        "Name",
        |h: &Handle| h.world.borrow().objects[&h.id].name.clone(),
        |h: &Handle, name: String| {
            h.world.borrow_mut().objects.get_mut(&h.id).unwrap().name = name;
        },
    );

    let (c, w) = (classes.clone(), world.clone());
    root.getter_dyn("Parent", "Node?", move |cx, h| {
        let parent = w.borrow().objects[&h.id].parent;
        Ok(parent.map_or(Value::Nil, |p| object(cx, &c, &w, p)))
    })?;

    let (c, w) = (classes.clone(), world.clone());
    root.method_dyn(
        "FindFirstChild",
        "(Node, string) -> Node?",
        move |cx, h, args| {
            let name = args.first().and_then(Value::as_str).unwrap_or_default();
            let found = w.borrow().child(h.id, name);
            Ok(vec![found.map_or(Value::Nil, |id| object(cx, &c, &w, id))])
        },
    )?;
    root.method_dyn("IsA", "(Node, string) -> boolean", |_, h, args| {
        let class = h.world.borrow().objects[&h.id].class;
        let wanted = args.first().and_then(Value::as_str).unwrap_or_default();
        Ok(vec![Value::Bool(is_a(class, wanted))])
    })?;

    // an event, kept simple: scripts hand over a function and the host keeps it
    root.method("OnTouched", |h: &Handle, f: Function| {
        let mut world = h.world.borrow_mut();
        world.objects.get_mut(&h.id).unwrap().touched.push(f);
    });

    // children by name, `world.Lamp`. members always win over this
    let (c, w) = (classes.clone(), world.clone());
    root.index(move |cx, h, name| {
        let found = w.borrow().child(h.id, name);
        Ok(found.map(|id| object(cx, &c, &w, id)))
    });

    // and what all that means to strict scripts
    engine.declare_index("Node", "Node")?;
    engine.declare_class_param("Node", "IsA", 0)?;

    Ok(classes)
}

// ─ Running It ────────────────────────────────────────────────────────────────

#[derive(PartialEq)]
enum Identity {
    Game,
    Core,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let world = Rc::new(RefCell::new(World::default()));
    let (root, lamp, door) = {
        let mut w = world.borrow_mut();
        let root = w.add("Folder", "World", None);
        let lamp = w.add("Shape", "Lamp", Some(root));
        let door = w.add("Shape", "Door", Some(root));
        (root, lamp, door)
    };

    let mut engine = Engine::new();
    engine.open_tasks();
    engine.set_instruction_limit(Some(1_000_000));
    let classes = register(&mut engine, &world)?;

    let root_obj = object(&mut engine.context(), &classes, &world, root);
    engine.set_global("world", root_obj);
    engine.declare("world", "Folder")?;

    // a native that cares which script called it
    engine.register("reset_all", |cx: &mut Context| -> Result<(), ScriptError> {
        let core = cx
            .caller_environment()
            .and_then(|env| env.data::<Identity>())
            .is_some_and(|id| *id == Identity::Core);
        if !core {
            return Err(ScriptError::new("reset_all is for core scripts"));
        }
        println!("[host] resetting everything");
        Ok(())
    });

    // each script gets its own globals, its own `script`, and who it is
    let mut run = |name: &str, identity: Identity, source: &str| {
        let env = engine.create_environment();
        env.set_data(identity);
        let me = object(&mut engine.context(), &classes, &world, door);
        engine.context().set(env.globals(), "script", me)?;
        let chunk = engine.compile_in(&env, name, source)?;
        Ok::<_, Box<dyn std::error::Error>>(engine.spawn_chunk_in(&env, &chunk)?)
    };

    run(
        "lamp.rhue",
        Identity::Game,
        r#"--!strict
        local lamp = world.Lamp -- a Node, all the checker knows from a name
        print(lamp.Name, lamp.ClassName)
        if lamp:IsA("Shape") then
            -- a Shape in here, so these check
            lamp.Transparency = 0.5
            lamp.Anchored = true
            print(lamp.Transparency, lamp.Anchored)
        end
        print(world:FindFirstChild("Lamp") == lamp) -- the same object both ways

        lamp:OnTouched(function(by)
            print("touched by " .. by.Name)
        end)

        print(pcall(reset_all)) -- not a core script
        "#,
    )?;
    run("core.rhue", Identity::Core, "reset_all()")?;
    let spinner = run(
        "spinner.rhue",
        Identity::Game,
        r#"
        while true do
            print("spinning", script.Name)
            task.wait(1)
        end
        "#,
    )?;
    drop(run);

    // the host fires the event, each handler on a thread of its own
    let handlers = world.borrow().objects[&lamp].touched.clone();
    for f in handlers {
        let by = object(&mut engine.context(), &classes, &world, door);
        engine.spawn_function(&f, vec![by])?;
    }

    // the spinner's script got disabled, it stops wherever it was
    engine.context().kill_thread(spinner.thread());
    for error in engine.step(1.0) {
        eprint!("{}", error.render(true));
    }
    println!(
        "spinner: {:?}",
        engine.context().thread_end(spinner.thread())
    );

    // and what the standalone tools need to know about all of it
    println!("\n{}", engine.definitions());
    Ok(())
}
