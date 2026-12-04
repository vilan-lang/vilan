//! A struct's SHAPE for keys made from run-time data (B711 S4,
//! `proposal/struct-keys.md` §3.6): every place a key rooted at a type can
//! name, as a table both emitters render the same way.
//!
//! `std::key::erased` reads a key from text (`AnyKey<S>::parse`) and from the
//! wire (`Key<S, F>`'s `Wire` impl) by walking this table, so a step that
//! names no place of the root is refused there and a key it builds reaches
//! exactly the place a literal of the same path would. The compiler builds
//! the table at each instance that asks for it (`shape_of<S>()`), so a type
//! nothing asks of has none: a program that never names `AnyKey` pays nothing.
//!
//! # The table
//!
//! One node per distinct TYPE reachable from the root through the steps a key
//! literal can take — a struct's fields, an enum variant's payload slots, a
//! list's or a fixed array's elements, a map's values — the root first, the
//! rest in the order a breadth-first walk meets them. A type met twice is one
//! node, so a recursive type is a finite table with a cycle in it. Each node
//! has a FORM, and for each form the names and child nodes of its steps:
//!
//! | Form | Steps | `names` | `children` | `widths` | `extent` |
//! |---|---|---|---|---|---|
//! | struct | its fields | each field's name, `""` for one a key cannot name | each field's node | — | — |
//! | enum | its variants' payload slots | each variant's name, `""` for an `[internal]` std variant | every payload slot's node, variant by variant | each variant's payload width | — |
//! | list | a position | — | the element's node | — | — |
//! | array | a position below its length | — | the element's node | — | the length |
//! | map | an entry | — | the value's node | — | the kinds of `Hash` its key type makes |
//! | leaf | none | — | — | — | — |
//!
//! A type a key literal cannot step into is a leaf, exactly as the analyzer
//! refuses the step (`resolve_key_step`, `resolve_key_variant_step`): an
//! `external` struct, a tuple, a closure, and a RESOURCE (a key's place reads
//! by copy; a type holding a resource is one too). A struct field std labels
//! `[internal]` has no name in the table, since no program outside std can
//! name it.
//!
//! The emitters supply the type arithmetic ([`ShapeTypes`]): the JS emitter
//! mints no types and reads a declaration's parameters through a context,
//! the native one resolves to concrete type ids. What a node IS — its form,
//! its steps, its children — is decided here, once.

use crate::analyzer::Program;
use crate::fx::FxHashMap as HashMap;
use crate::id::Id;
use crate::type_::TypeId;

/// A node's form: a type no step enters.
pub const FORM_LEAF: usize = 0;
/// A node's form: a struct, entered by a field step.
pub const FORM_STRUCT: usize = 1;
/// A node's form: an enum, entered by a variant step.
pub const FORM_ENUM: usize = 2;
/// A node's form: a `List`, entered by a position step.
pub const FORM_LIST: usize = 3;
/// A node's form: a fixed array, entered by a position below its length.
pub const FORM_ARRAY: usize = 4;
/// A node's form: a `HashMap`, entered by an entry step.
pub const FORM_MAP: usize = 5;

/// A map key type whose `Hash` is a JS string (`str`, and every aggregate,
/// whose hash is its JSON text).
pub const HASH_TEXT: usize = 1;
/// A map key type whose `Hash` is a JS number (every integer and float type).
pub const HASH_NUMBER: usize = 2;
/// A map key type whose `Hash` is a JS boolean.
pub const HASH_BOOL: usize = 4;
/// A map key type whose `Hash` may be of any kind: a struct or an enum, whose
/// `Hashable` impl a program may write by hand.
pub const HASH_ANY: usize = HASH_TEXT | HASH_NUMBER | HASH_BOOL;

/// The head of a type, as an emitter resolves it: what [`build`] needs to
/// decide a node's form.
pub enum Head<H> {
    Struct(Id, Vec<H>),
    Enum(Id, Vec<H>),
    /// A fixed array: its element, and its length when the instance knows it.
    Array(H, Option<usize>),
    Tuple,
    /// Anything a key does not step into: a closure, a view, a type parameter
    /// left open.
    Other,
}

/// The type arithmetic of one emitter, at one instance.
pub trait ShapeTypes {
    /// A type as this emitter carries it while walking.
    type Handle: Clone;

    /// The head of `handle`, its arguments as handles.
    fn head(&mut self, handle: &Self::Handle) -> Head<Self::Handle>;

    /// `declared` — a field's or a payload slot's declared type — with its
    /// declaration's `generics` bound to `arguments`.
    fn declared(
        &mut self,
        generics: &[TypeId],
        arguments: &[Self::Handle],
        declared: TypeId,
    ) -> Self::Handle;

    /// A key equal for two handles exactly when they are one type.
    fn key(&mut self, handle: &Self::Handle) -> String;
}

/// One node of a [`Shape`]: see the module's table.
pub struct ShapeNode<H> {
    /// The node's type.
    pub handle: H,
    pub form: usize,
    /// The declaring struct or enum of a struct or enum node.
    pub owner: Option<Id>,
    pub names: Vec<String>,
    pub children: Vec<usize>,
    pub widths: Vec<usize>,
    pub extent: usize,
}

/// Every place a key rooted at a type can name: node 0 is the root.
pub struct Shape<H> {
    pub nodes: Vec<ShapeNode<H>>,
    /// Each node's [`ShapeTypes::key`], for [`Shape::node_of`].
    keys: HashMap<String, usize>,
}

impl<H> Shape<H> {
    /// The node whose type is `handle`'s, if the root reaches that type.
    pub fn node_of<T: ShapeTypes<Handle = H>>(&self, types: &mut T, handle: &H) -> Option<usize> {
        self.keys.get(&types.key(handle)).copied()
    }
}

/// The shape of `root`'s type.
pub fn build<T: ShapeTypes>(
    program: &Program<'_>,
    types: &mut T,
    root: T::Handle,
) -> Shape<T::Handle> {
    let mut shape = Shape {
        nodes: Vec::new(),
        keys: HashMap::default(),
    };
    // Each node declares itself RESOURCE-rooted (a `resource` declaration)
    // here; holding one is settled after the walk, over the finished table.
    let mut declared_resource: Vec<bool> = Vec::new();
    intern(&mut shape, types, root, &mut declared_resource);
    let mut cursor = 0;
    while cursor < shape.nodes.len() {
        let index = cursor;
        cursor += 1;
        let handle = shape.nodes[index].handle.clone();
        let mut node = ShapeNode {
            handle: handle.clone(),
            form: FORM_LEAF,
            owner: None,
            names: Vec::new(),
            children: Vec::new(),
            widths: Vec::new(),
            extent: 0,
        };
        let mut children: Vec<T::Handle> = Vec::new();
        let mut resource = false;
        match types.head(&handle) {
            Head::Struct(id, arguments) if program.list_struct_id == Some(id) => {
                if let Some(element) = arguments.first() {
                    node.form = FORM_LIST;
                    children.push(element.clone());
                }
            }
            Head::Struct(id, arguments) if program.hash_map_struct_id == Some(id) => {
                if let [key, value] = arguments.as_slice() {
                    node.form = FORM_MAP;
                    node.extent = hash_kinds(program, types, key);
                    children.push(value.clone());
                }
            }
            Head::Struct(id, arguments) => {
                if let Some(declaration) = program.structs.get(&id)
                    && !declaration.external
                {
                    resource = declaration.resource;
                    let in_std = program
                        .source_of(id)
                        .is_some_and(|source| program.std_sources.contains(&source));
                    node.form = FORM_STRUCT;
                    node.owner = Some(id);
                    for field in &declaration.fields {
                        let hidden = in_std && field.internal.is_some();
                        node.names.push(if hidden {
                            String::new()
                        } else {
                            field.name.to_string()
                        });
                        children.push(types.declared(
                            &declaration.generic_parameter_constraint_ids,
                            &arguments,
                            field.type_id,
                        ));
                    }
                }
            }
            Head::Enum(id, arguments) => {
                if let Some(declaration) = program.enums.get(&id) {
                    resource = declaration.resource;
                    let in_std = program
                        .source_of(id)
                        .is_some_and(|source| program.std_sources.contains(&source));
                    node.form = FORM_ENUM;
                    node.owner = Some(id);
                    for variant in &declaration.variants {
                        let hidden = in_std && variant.internal.is_some();
                        node.names.push(if hidden {
                            String::new()
                        } else {
                            variant.name.to_string()
                        });
                        node.widths.push(variant.data_type_ids.len());
                        for slot in &variant.data_type_ids {
                            children.push(types.declared(
                                &declaration.generic_parameter_constraint_ids,
                                &arguments,
                                *slot,
                            ));
                        }
                    }
                }
            }
            Head::Array(element, Some(length)) => {
                node.form = FORM_ARRAY;
                node.extent = length;
                children.push(element);
            }
            Head::Array(_, None) | Head::Tuple | Head::Other => {}
        }
        node.children = children
            .into_iter()
            .map(|child| intern(&mut shape, types, child, &mut declared_resource))
            .collect();
        declared_resource[index] = resource;
        shape.nodes[index] = node;
    }
    // A node holding a resource is one (destruction.md §3): the least fixed
    // point over the table, cycles included, from the declared ones.
    let mut resource = declared_resource;
    loop {
        let mut changed = false;
        for index in 0..shape.nodes.len() {
            if !resource[index]
                && shape.nodes[index]
                    .children
                    .iter()
                    .any(|child| resource[*child])
            {
                resource[index] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    // A key's place reads by copy, so a resource is a leaf: no step enters it.
    for (node, resource) in shape.nodes.iter_mut().zip(resource) {
        if resource {
            node.form = FORM_LEAF;
            node.owner = None;
            node.names.clear();
            node.children.clear();
            node.widths.clear();
            node.extent = 0;
        }
    }
    shape
}

/// The node of `handle`'s type, made the first time it is met (the walk in
/// [`build`] then fills it in, in the order nodes are made).
fn intern<T: ShapeTypes>(
    shape: &mut Shape<T::Handle>,
    types: &mut T,
    handle: T::Handle,
    declared_resource: &mut Vec<bool>,
) -> usize {
    let key = types.key(&handle);
    if let Some(index) = shape.keys.get(&key) {
        return *index;
    }
    let index = shape.nodes.len();
    shape.keys.insert(key, index);
    shape.nodes.push(ShapeNode {
        handle,
        form: FORM_LEAF,
        owner: None,
        names: Vec::new(),
        children: Vec::new(),
        widths: Vec::new(),
        extent: 0,
    });
    declared_resource.push(false);
    index
}

/// The kinds of `Hash` a map key type makes (`HASH_*`), for an entry step read
/// back from text or the wire: `str` a string, every number type a number,
/// `bool` a boolean, a list, an array and a tuple the JSON text of their
/// value. A struct or an enum the program (or std) declares has all three:
/// its derived `Hashable` answers the JSON text of its value, and a
/// hand-written one may answer any `Hash` (`self.id.hash()`, a number). The
/// kinds only refuse an entry no key of the map's type could be — a number
/// under a `str` map — as a literal's types do; an entry of a kind the type
/// never makes reaches nothing, and the one spelling that could stand for two
/// hashes (`null`, a non-finite float's) is refused whatever the kinds
/// (`std::key::erased`'s `hash_fits`). `0` for a key type that is no value a
/// key's subscript reads back (a type parameter left open, a closure, a map,
/// an external type other than the scalars — `Hash` itself among them).
fn hash_kinds<T: ShapeTypes>(program: &Program<'_>, types: &mut T, key: &T::Handle) -> usize {
    match types.head(key) {
        Head::Struct(id, _) if program.list_struct_id == Some(id) => HASH_TEXT,
        Head::Struct(id, _) => match program.structs.get(&id) {
            Some(declaration) if declaration.external => {
                let in_std = program
                    .source_of(id)
                    .is_some_and(|source| program.std_sources.contains(&source));
                match declaration.name {
                    "str" if in_std => HASH_TEXT,
                    "i8" | "u8" | "i16" | "u16" | "i32" | "u32" | "i53" | "u53" | "usize"
                    | "f32" | "f64"
                        if in_std =>
                    {
                        HASH_NUMBER
                    }
                    _ => 0,
                }
            }
            Some(_) if program.hash_map_struct_id != Some(id) => HASH_ANY,
            _ => 0,
        },
        Head::Enum(id, _) if program.bool_enum_id == Some(id) => HASH_BOOL,
        Head::Enum(..) => HASH_ANY,
        Head::Array(..) | Head::Tuple => HASH_TEXT,
        Head::Other => 0,
    }
}
