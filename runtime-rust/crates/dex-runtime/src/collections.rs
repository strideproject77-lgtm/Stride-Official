//! Managed `HashMap`, `LinkedHashMap`, `TreeMap`, `HashSet` and `LinkedHashSet`.
//!
//! Strings and boxed primitives compare by value, `null` is a valid key, and
//! every other object compares by identity: application `equals`/`hashCode`
//! overrides are not invoked yet. Key, value and entry views are snapshots, not
//! live views. Iteration follows insertion order.
use crate::heap::ManagedHeap;
use crate::hierarchy::{ClassHierarchy, RuntimeClass};
use crate::types::Value;
use std::cmp::Ordering;

const VALUE: &str = "__stride_hashmap_entry_";
const KEY: &str = "__stride_hashmap_key_";
const ORDER: &str = "__stride_hashmap_order_";
const SIZE: &str = "__stride_hashmap_size";
const NEXT: &str = "__stride_hashmap_next";
const ENTRY_CLASS: &str = "Ljava/util/HashMap$StrideEntry;";
const MAX_ENTRIES: i32 = 100_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Map,
    Set,
}

fn kind_of(hierarchy: &ClassHierarchy, class: &str) -> Option<Kind> {
    let mut current = class;
    for _ in 0..16 {
        match current {
            "Ljava/util/HashMap;" | "Ljava/util/LinkedHashMap;" | "Ljava/util/WeakHashMap;"
                | "Ljava/util/TreeMap;" => return Some(Kind::Map),
            "Ljava/util/HashSet;" | "Ljava/util/LinkedHashSet;" => return Some(Kind::Set),
            _ => current = hierarchy.get_class(current)?.superclass_descriptor.as_deref()?,
        }
    }
    None
}

/// The equality identity of a guest value, as used by hashed collections.
pub(crate) fn equality_key(heap: &ManagedHeap, value: Value) -> Result<String, String> {
    let id = match value {
        Value::Null | Value::Object(0) | Value::Int(0) => return Ok("n".to_owned()),
        Value::Object(id) => id,
        other => return Err(format!("Unsupported non-object collection element {other:?}")),
    };
    if let Ok(text) = heap.get_string(id) {
        return Ok(format!("s{text}"));
    }
    let class = heap.get(id).map_err(|error| format!("Invalid collection element: {error:?}"))?
        .class_descriptor().to_owned();
    if matches!(class.as_str(), "Ljava/lang/Boolean;" | "Ljava/lang/Byte;" | "Ljava/lang/Short;"
        | "Ljava/lang/Character;" | "Ljava/lang/Integer;" | "Ljava/lang/Long;"
        | "Ljava/lang/Float;" | "Ljava/lang/Double;")
    {
        let boxed = heap.get_instance_field(id, "value")
            .map_err(|error| format!("Boxed element has no value: {error:?}"))?;
        return Ok(format!("b{class}{boxed:?}"));
    }
    Ok(format!("o{id}"))
}

fn heap_error(error: crate::heap::HeapError) -> String {
    format!("collection storage failed: {error:?}")
}

fn read(heap: &ManagedHeap, object: u32, field: &str) -> Result<Option<Value>, String> {
    if heap.has_instance_field(object, field).map_err(heap_error)? {
        heap.get_instance_field(object, field).map(Some).map_err(heap_error)
    } else {
        Ok(None)
    }
}

fn counter(heap: &ManagedHeap, object: u32, field: &str) -> Result<i32, String> {
    Ok(match read(heap, object, field)? {
        Some(Value::Int(value)) if value >= 0 => value,
        _ => 0,
    })
}

/// Inserts or replaces a mapping and returns the previous value, if any.
fn put(heap: &mut ManagedHeap, object: u32, key: Value, value: Value) -> Result<Option<Value>, String> {
    let identity = equality_key(heap, key)?;
    let value_field = format!("{VALUE}{identity}");
    let previous = read(heap, object, &value_field)?;
    if previous.is_none() {
        let size = counter(heap, object, SIZE)?;
        if size >= MAX_ENTRIES {
            return Err("java.lang.OutOfMemoryError: collection entry limit reached".into());
        }
        let order = counter(heap, object, NEXT)?;
        heap.set_instance_field(object, &format!("{KEY}{identity}"), key).map_err(heap_error)?;
        heap.set_instance_field(object, &format!("{ORDER}{identity}"), Value::Int(order)).map_err(heap_error)?;
        heap.set_instance_field(object, NEXT, Value::Int(order.saturating_add(1))).map_err(heap_error)?;
        heap.set_instance_field(object, SIZE, Value::Int(size + 1)).map_err(heap_error)?;
    }
    heap.set_instance_field(object, &value_field, value).map_err(heap_error)?;
    Ok(previous)
}

fn remove(heap: &mut ManagedHeap, object: u32, key: Value) -> Result<Option<Value>, String> {
    let identity = equality_key(heap, key)?;
    let Some(previous) = read(heap, object, &format!("{VALUE}{identity}"))? else { return Ok(None) };
    for prefix in [VALUE, KEY, ORDER] {
        heap.remove_instance_field(object, &format!("{prefix}{identity}")).map_err(heap_error)?;
    }
    let size = counter(heap, object, SIZE)?;
    heap.set_instance_field(object, SIZE, Value::Int((size - 1).max(0))).map_err(heap_error)?;
    Ok(Some(previous))
}

/// `(key, value)` pairs; TreeMap iterates in natural key order, other maps in insertion order.
fn entries(heap: &ManagedHeap, object: u32) -> Result<Vec<(Value, Value)>, String> {
    let mut ordered = Vec::new();
    for field in heap.instance_field_names(object).map_err(heap_error)? {
        let Some(identity) = field.strip_prefix(VALUE) else { continue };
        let value = heap.get_instance_field(object, &field).map_err(heap_error)?;
        let key = read(heap, object, &format!("{KEY}{identity}"))?.unwrap_or(Value::Null);
        ordered.push((counter(heap, object, &format!("{ORDER}{identity}"))?, key, value));
    }
    ordered.sort_by_key(|entry| entry.0);
    let mut result: Vec<(Value, Value)> = ordered.into_iter()
        .map(|(_, key, value)| (key, value)).collect();
    if heap.get(object).map_err(heap_error)?.class_descriptor() == "Ljava/util/TreeMap;" {
        for index in 1..result.len() {
            let mut cursor = index;
            while cursor > 0 && natural_compare(heap, result[cursor].0, result[cursor - 1].0)? == Ordering::Less {
                result.swap(cursor, cursor - 1);
                cursor -= 1;
            }
        }
    }
    Ok(result)
}


/// Natural ordering for TreeMap's common Java key types. Strings compare by
/// UTF-16 code units; boxed primitive keys compare by their Java value.
fn natural_compare(heap: &ManagedHeap, left: Value, right: Value) -> Result<Ordering, String> {
    let left_id = left.as_object().filter(|id| *id != 0)
        .ok_or("java.lang.NullPointerException: TreeMap does not accept null keys")?;
    let right_id = right.as_object().filter(|id| *id != 0)
        .ok_or("java.lang.NullPointerException: TreeMap does not accept null keys")?;
    if let (Ok(a), Ok(b)) = (heap.get_string(left_id), heap.get_string(right_id)) {
        return Ok(a.encode_utf16().cmp(b.encode_utf16()));
    }
    let left_class = heap.get(left_id).map_err(heap_error)?.class_descriptor().to_owned();
    let right_class = heap.get(right_id).map_err(heap_error)?.class_descriptor().to_owned();
    if left_class != right_class {
        return Err(format!("java.lang.ClassCastException: {} cannot be compared with {}", left_class, right_class));
    }
    let left_value = heap.get_instance_field(left_id, "value").map_err(heap_error)?;
    let right_value = heap.get_instance_field(right_id, "value").map_err(heap_error)?;
    match (left_class.as_str(), left_value, right_value) {
        ("Ljava/lang/Integer;" | "Ljava/lang/Short;" | "Ljava/lang/Byte;" | "Ljava/lang/Character;" | "Ljava/lang/Boolean;", Value::Int(a), Value::Int(b)) => Ok(a.cmp(&b)),
        ("Ljava/lang/Long;", Value::Long(a), Value::Long(b)) => Ok(a.cmp(&b)),
        ("Ljava/lang/Float;", Value::Float(a), Value::Float(b)) => Ok(a.total_cmp(&b)),
        ("Ljava/lang/Double;", Value::Double(a), Value::Double(b)) => Ok(a.total_cmp(&b)),
        _ => Err(format!("java.lang.ClassCastException: {} has no supported natural ordering", left_class)),
    }
}

fn validate_tree_map_key(heap: &ManagedHeap, receiver: u32, key: Value) -> Result<(), String> {
    if key.as_object().filter(|id| *id != 0).is_none() {
        return Err("java.lang.NullPointerException: TreeMap does not accept null keys".into());
    }
    for (existing, _) in entries(heap, receiver)? {
        let _ = natural_compare(heap, existing, key)?;
    }
    Ok(())
}

/// LinkedHashMap(accessOrder=true): move a just-read entry to the
/// most-recently-used end of the iteration order.
fn touch_access_order(heap: &mut ManagedHeap, object: u32, identity: &str) -> Result<(), String> {
    let access_order = match read(heap, object, "__stride_hashmap_access_order")? {
        Some(Value::Int(1)) => true,
        _ => return Ok(()),
    };
    if !access_order { return Ok(()); }
    let next = counter(heap, object, NEXT)?;
    heap.set_instance_field(object, &format!("{ORDER}{identity}"), Value::Int(next))
        .map_err(heap_error)?;
    heap.set_instance_field(object, NEXT, Value::Int(next.saturating_add(1))).map_err(heap_error)?;
    Ok(())
}

fn clear(heap: &mut ManagedHeap, object: u32) -> Result<(), String> {
    for field in heap.instance_field_names(object).map_err(heap_error)? {
        if [VALUE, KEY, ORDER].iter().any(|prefix| field.starts_with(prefix)) {
            heap.remove_instance_field(object, &field).map_err(heap_error)?;
        }
    }
    heap.set_instance_field(object, SIZE, Value::Int(0)).map_err(heap_error)
}

pub(crate) fn iterator(heap: &mut ManagedHeap, items: &[Value]) -> Result<Value, String> {
    let iterator = heap.allocate_instance("Ljava/util/ArrayList$StrideIterator;").map_err(heap_error)?;
    heap.set_instance_field(iterator, "__stride_arraylist_iterator_cursor", Value::Int(0)).map_err(heap_error)?;
    heap.set_instance_field(iterator, "__stride_arraylist_iterator_size", Value::Int(items.len() as i32))
        .map_err(heap_error)?;
    for (index, item) in items.iter().enumerate() {
        heap.set_instance_field(iterator, &format!("__stride_arraylist_iterator_entry_{index}"), *item)
            .map_err(heap_error)?;
    }
    Ok(Value::Object(iterator))
}

fn new_set(heap: &mut ManagedHeap, items: &[Value]) -> Result<Value, String> {
    let set = heap.allocate_instance("Ljava/util/LinkedHashSet;").map_err(heap_error)?;
    heap.set_instance_field(set, SIZE, Value::Int(0)).map_err(heap_error)?;
    for item in items {
        put(heap, set, *item, *item)?;
    }
    Ok(Value::Object(set))
}

fn new_list(heap: &mut ManagedHeap, items: &[Value]) -> Result<Value, String> {
    let list = heap.allocate_instance("Ljava/util/ArrayList;").map_err(heap_error)?;
    heap.set_instance_field(list, "__stride_arraylist_size", Value::Int(items.len() as i32)).map_err(heap_error)?;
    for (index, item) in items.iter().enumerate() {
        heap.set_instance_field(list, &format!("__stride_arraylist_entry_{index}"), *item).map_err(heap_error)?;
    }
    Ok(Value::Object(list))
}

/// The elements of any collection this runtime manages.
pub(crate) fn elements(heap: &ManagedHeap, hierarchy: &ClassHierarchy, source: Value) -> Result<Vec<Value>, String> {
    let id = source.as_object().filter(|id| *id != 0).ok_or("java.lang.NullPointerException: collection")?;
    let class = heap.get(id).map_err(heap_error)?.class_descriptor().to_owned();
    if kind_of(hierarchy, &class) == Some(Kind::Set) {
        return Ok(entries(heap, id)?.into_iter().map(|(key, _)| key).collect());
    }
    if class == "Ljava/util/ArrayList;" {
        return (0..counter(heap, id, "__stride_arraylist_size")?)
            .map(|index| heap.get_instance_field(id, &format!("__stride_arraylist_entry_{index}")).map_err(heap_error))
            .collect();
    }
    // App-defined Collection implementations (kotlin stdlib ships R8-renamed
    // array-backed list views, e.g. kotlin/collections/l holding one Object[]
    // plus a read-only flag). Real ART enumerates them through iterator();
    // Stride mirrors that by reading the single backing object-array field.
    if hierarchy.is_assignable_from("Ljava/util/Collection;", &class) {
        let mut backing_array: Option<u32> = None;
        let mut field_count = 0usize;
        for field in heap.instance_field_names(id).map_err(heap_error)? {
            field_count += 1;
            if let Ok(Value::Object(candidate)) = heap.get_instance_field(id, &field) {
                if candidate == 0 { continue; }
                if let Ok(object) = heap.get(candidate) {
                    if matches!(object, crate::heap::HeapObject::Array(_)) {
                        backing_array = Some(candidate);
                    }
                }
            }
        }
        if let Some(array) = backing_array {
            let length = heap.array_length(array).map_err(heap_error)?;
            return (0..length as i32)
                .map(|index| heap.get_array_element(array, index).map_err(heap_error))
                .collect();
        }
        if field_count == 0 {
            // Field-less singleton collections (kotlin EmptyList) hold no elements.
            return Ok(Vec::new());
        }
        let mut linked: Option<u32> = None;
        for field in heap.instance_field_names(id).map_err(heap_error)? {
            if let Ok(Value::Object(candidate)) = heap.get_instance_field(id, &field) {
                if candidate != 0 && heap.get(candidate).map(|o| o.class_descriptor().to_owned())
                    .map(|descriptor| descriptor == "Ljava/util/LinkedList;" || descriptor == "Ljava/util/ArrayDeque;")
                    .unwrap_or(false) {
                    linked = Some(candidate);
                }
            }
        }
        if let Some(list) = linked {
            // Managed deque storage: size field + per-index element fields from head.
            let size = heap.get_instance_field(list, "__stride_deque_size")
                .ok().map(|v| v.as_int()).unwrap_or(0);
            let head = heap.get_instance_field(list, "__stride_deque_head")
                .ok().map(|v| v.as_int()).unwrap_or(0);
            let mut items = Vec::with_capacity(size.max(0) as usize);
            for index in 0..size {
                let field = format!("__stride_deque_e_{}", head.wrapping_add(index));
                if let Ok(value) = heap.get_instance_field(list, &field) {
                    items.push(value);
                }
            }
            return Ok(items);
        }
    }
    Err(format!("Unsupported source collection {class}"))
}

/// `new ArrayList(int)`: capacity is only a hint, so the list starts empty.
fn init_array_list(heap: &mut ManagedHeap, args: &[Value]) -> Result<bool, String> {
    let Some(list) = args.first().and_then(Value::as_object).filter(|id| *id != 0) else { return Ok(false) };
    if heap.get(list).map_err(heap_error)?.class_descriptor() != "Ljava/util/ArrayList;" {
        return Ok(false);
    }
    if args.get(1).map(Value::as_int).unwrap_or(0) < 0 {
        return Err("java.lang.IllegalArgumentException: Illegal Capacity".into());
    }
    heap.set_instance_field(list, "__stride_arraylist_size", Value::Int(0)).map_err(heap_error)?;
    Ok(true)
}

/// Executes a collection method. `Ok(None)` means the call is not handled here.
/// The inner option is the method's return value.
pub(crate) fn invoke(
    heap: &mut ManagedHeap,
    hierarchy: &ClassHierarchy,
    declared: &str,
    name: &str,
    prototype: &str,
    args: &[Value],
) -> Result<Option<Option<Value>>, String> {
    if declared == ENTRY_CLASS || declared == "Ljava/util/Map$Entry;" {
        let field = match name {
            "getKey" => "key",
            "getValue" => "value",
            _ => return Ok(None),
        };
        let Some(entry) = args.first().and_then(Value::as_object).filter(|id| *id != 0) else { return Ok(None) };
        if heap.get(entry).map_err(heap_error)?.class_descriptor() != ENTRY_CLASS {
            return Ok(None);
        }
        return Ok(Some(Some(heap.get_instance_field(entry, field).map_err(heap_error)?)));
    }
    if !declared.starts_with("Ljava/") {
        return Ok(None);
    }
    if declared == "Ljava/util/ArrayList;" && name == "<init>" && prototype == "(I)V" {
        return Ok(init_array_list(heap, args)?.then_some(None));
    }
    if declared == "Ljava/util/ArrayList;" && name == "<init>" && prototype == "(Ljava/util/Collection;)V" {
        let Some(list) = args.first().and_then(Value::as_object).filter(|id| *id != 0) else { return Ok(None) };
        if heap.get(list).map_err(heap_error)?.class_descriptor() != "Ljava/util/ArrayList;" {
            return Ok(None);
        }
        let source = args.get(1).copied().ok_or("ArrayList.<init>(Collection) is missing its source")?;
        let items = elements(heap, hierarchy, source)?;
        heap.set_instance_field(list, "__stride_arraylist_size", Value::Int(items.len() as i32)).map_err(heap_error)?;
        for (index, item) in items.iter().enumerate() {
            heap.set_instance_field(list, &format!("__stride_arraylist_entry_{index}"), *item).map_err(heap_error)?;
        }
        return Ok(Some(None));
    }
    if declared == "Ljava/util/ArrayList;" && matches!((name, prototype), ("ensureCapacity", "(I)V") | ("trimToSize", "()V")) {
        return Ok(Some(None)); // capacity is only a hint on the managed list
    }
    let Some(receiver) = args.first().and_then(Value::as_object).filter(|id| *id != 0) else { return Ok(None) };
    let Ok(object) = heap.get(receiver) else { return Ok(None) };
    let Some(kind) = kind_of(hierarchy, object.class_descriptor()) else { return Ok(None) };
    let argument = |index: usize| args.get(index).copied()
        .ok_or_else(|| format!("{name}{prototype} is missing argument {index}"));
    let boolean = |value: bool| Some(Value::Int(i32::from(value)));
    let absent = Value::Object(0);
    let result = match (kind, name, prototype) {
        // `HashMap.<init>()V` keeps its dedicated interpreter intrinsic.
        (_, "<init>", "(I)V" | "(IF)V" | "(IFZ)V") => {
            // LinkedHashMap(int, float, boolean accessOrder) is the LruCache
            // constructor (androidx.collection). The access-order flag is kept
            // so `get` can move entries to the most-recently-used position,
            // which LruCache eviction depends on.
            if prototype == "(IFZ)V" {
                let access_order = i32::from(argument(3)?.as_int() != 0);
                heap.set_instance_field(receiver, "__stride_hashmap_access_order", Value::Int(access_order))
                    .map_err(heap_error)?;
            }
            heap.set_instance_field(receiver, SIZE, Value::Int(0)).map_err(heap_error)?;
            None
        }
        (_, "<init>", "()V") => {
            heap.set_instance_field(receiver, SIZE, Value::Int(0)).map_err(heap_error)?;
            None
        }
        (Kind::Set, "<init>", "(Ljava/util/Collection;)V") => {
            heap.set_instance_field(receiver, SIZE, Value::Int(0)).map_err(heap_error)?;
            for item in elements(heap, hierarchy, argument(1)?)? {
                put(heap, receiver, item, item)?;
            }
            None
        }
        (Kind::Map, "<init>", "(Ljava/util/Map;)V") => {
            heap.set_instance_field(receiver, SIZE, Value::Int(0)).map_err(heap_error)?;
            let source = argument(1)?.as_object().filter(|id| *id != 0)
                .ok_or("java.lang.NullPointerException: map")?;
            for (key, value) in entries(heap, source)? {
                put(heap, receiver, key, value)?;
            }
            None
        }
        (_, "size", "()I") => Some(Value::Int(counter(heap, receiver, SIZE)?)),
        (_, "isEmpty", "()Z") => boolean(counter(heap, receiver, SIZE)? == 0),
        (_, "clear", "()V") => {
            clear(heap, receiver)?;
            None
        }
        (Kind::Map, "get", "(Ljava/lang/Object;)Ljava/lang/Object;") => {
            let key = argument(1)?;
            if object.class_descriptor() == "Ljava/util/TreeMap;" { validate_tree_map_key(heap, receiver, key)?; }
            let identity = equality_key(heap, key)?;
            let found = read(heap, receiver, &format!("{VALUE}{identity}"))?;
            if found.is_some() {
                touch_access_order(heap, receiver, &identity)?;
            }
            Some(found.unwrap_or(absent))
        }
        (Kind::Map, "getOrDefault", "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;") => {
            let identity = equality_key(heap, argument(1)?)?;
            let found = read(heap, receiver, &format!("{VALUE}{identity}"))?;
            if found.is_some() {
                touch_access_order(heap, receiver, &identity)?;
            }
            Some(match found { Some(value) => value, None => argument(2)? })
        }
        (Kind::Map, "containsKey", "(Ljava/lang/Object;)Z") => {
            let identity = equality_key(heap, argument(1)?)?;
            boolean(read(heap, receiver, &format!("{VALUE}{identity}"))?.is_some())
        }
        (Kind::Map, "containsValue", "(Ljava/lang/Object;)Z") => {
            let wanted = equality_key(heap, argument(1)?)?;
            let mut found = false;
            for (_, value) in entries(heap, receiver)? {
                found |= equality_key(heap, value)? == wanted;
            }
            boolean(found)
        }
        (Kind::Map, "put", "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;") => {
            let key = argument(1)?;
            if object.class_descriptor() == "Ljava/util/TreeMap;" { validate_tree_map_key(heap, receiver, key)?; }
            Some(put(heap, receiver, key, argument(2)?)?.unwrap_or(absent))
        }
        (Kind::Map, "putIfAbsent", "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;") => {
            let (key, value) = (argument(1)?, argument(2)?);
            let identity = equality_key(heap, key)?;
            match read(heap, receiver, &format!("{VALUE}{identity}"))? {
                // A present null mapping counts as absent.
                Some(existing) if !matches!(existing, Value::Null | Value::Object(0)) => Some(existing),
                _ => Some(put(heap, receiver, key, value)?.unwrap_or(absent)),
            }
        }
        (Kind::Map, "remove", "(Ljava/lang/Object;)Ljava/lang/Object;") => {
            Some(remove(heap, receiver, argument(1)?)?.unwrap_or(absent))
        }
        (Kind::Map, "putAll", "(Ljava/util/Map;)V") => {
            let source = argument(1)?.as_object().filter(|id| *id != 0)
                .ok_or("java.lang.NullPointerException: putAll source")?;
            for (key, value) in entries(heap, source)? {
                put(heap, receiver, key, value)?;
            }
            None
        }
        (Kind::Map, "keySet", "()Ljava/util/Set;") => {
            let keys: Vec<Value> = entries(heap, receiver)?.into_iter().map(|(key, _)| key).collect();
            Some(new_set(heap, &keys)?)
        }
        (Kind::Map, "values", "()Ljava/util/Collection;") => {
            let values: Vec<Value> = entries(heap, receiver)?.into_iter().map(|(_, value)| value).collect();
            Some(new_list(heap, &values)?)
        }
        (Kind::Map, "entrySet", "()Ljava/util/Set;") => {
            let mut views = Vec::new();
            for (key, value) in entries(heap, receiver)? {
                let view = heap.allocate_instance(ENTRY_CLASS).map_err(heap_error)?;
                heap.set_instance_field(view, "key", key).map_err(heap_error)?;
                heap.set_instance_field(view, "value", value).map_err(heap_error)?;
                views.push(Value::Object(view));
            }
            Some(new_set(heap, &views)?)
        }
        (Kind::Map, "iterator", "()Ljava/util/Iterator;") => {
            let values: Vec<Value> = entries(heap, receiver)?.into_iter().map(|(_, value)| value).collect();
            Some(iterator(heap, &values)?)
        }
        (Kind::Set, "iterator", "()Ljava/util/Iterator;") => {
            let keys: Vec<Value> = entries(heap, receiver)?.into_iter().map(|(key, _)| key).collect();
            Some(iterator(heap, &keys)?)
        }
        (Kind::Set, "add", "(Ljava/lang/Object;)Z") => {
            let item = argument(1)?;
            boolean(put(heap, receiver, item, item)?.is_none())
        }
        (Kind::Set, "addAll", "(Ljava/util/Collection;)Z") => {
            let mut changed = false;
            for item in elements(heap, hierarchy, argument(1)?)? {
                changed |= put(heap, receiver, item, item)?.is_none();
            }
            boolean(changed)
        }
        (Kind::Set, "contains", "(Ljava/lang/Object;)Z") => {
            let identity = equality_key(heap, argument(1)?)?;
            boolean(read(heap, receiver, &format!("{VALUE}{identity}"))?.is_some())
        }
        (Kind::Set, "remove", "(Ljava/lang/Object;)Z") => boolean(remove(heap, receiver, argument(1)?)?.is_some()),
        _ => return Ok(None),
    };
    Ok(Some(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(heap: &mut ManagedHeap, declared: &str, name: &str, prototype: &str, args: &[Value]) -> Option<Value> {
        invoke(heap, &ClassHierarchy::new(), declared, name, prototype, args)
            .unwrap().unwrap_or_else(|| panic!("{name}{prototype} was not handled"))
    }

    
    #[test]
    fn array_list_copy_constructor_copies_a_managed_list() {
        let mut heap = ManagedHeap::default();
        let source = new_list(&mut heap, &[Value::Int(4), Value::Int(8)]).unwrap();
        let copy = Value::Object(heap.allocate_instance("Ljava/util/ArrayList;").unwrap());
        run(&mut heap, "Ljava/util/ArrayList;", "<init>", "(Ljava/util/Collection;)V", &[copy, source]);
        let items = elements(&heap, &ClassHierarchy::new(), copy).unwrap();
        assert_eq!(items, vec![Value::Int(4), Value::Int(8)]);
    }

    #[test]
    #[test]
    fn app_collection_with_a_backing_array_enumerates_like_art() {
        // kotlin/collections/l (Subway Surfers): a Collection implementation
        // holding one Object[] field. ART enumerates it through iterator();
        // Stride reads the single backing object-array field (first-wins
        // multidex + WindowMetricsCalculatorCompat hit this).
        let mut heap = ManagedHeap::default();
        let mut hierarchy = ClassHierarchy::new();
        hierarchy.register_class(RuntimeClass::new(
            "Lkotlin/collections/l;",
            Some("Ljava/lang/Object;"),
        ));
        hierarchy.get_class_mut("Lkotlin/collections/l;").unwrap()
            .interface_descriptors.push("Ljava/util/Collection;".to_owned());

        let view = heap.allocate_instance("Lkotlin/collections/l;").unwrap();
        let array = heap.allocate_array("[Ljava/lang/Object;", 3).unwrap();
        let a = Value::Object(heap.allocate_string("a").unwrap());
        let b = Value::Object(heap.allocate_string("b").unwrap());
        heap.set_array_element(array, 0, a).unwrap();
        heap.set_array_element(array, 1, b).unwrap();
        heap.set_array_element(array, 2, Value::Null).unwrap();
        heap.set_instance_field(view, "a", Value::Object(array)).unwrap();
        heap.set_instance_field(view, "b", Value::Int(0)).unwrap();

        let items = elements(&heap, &hierarchy, Value::Object(view)).unwrap();
        assert_eq!(items, vec![a, b, Value::Null]);

        // A field-less singleton collection (kotlin EmptyList) is empty.
        let empty = heap.allocate_instance("Lkotlin/collections/EmptyList;").unwrap();
        hierarchy.register_class(RuntimeClass::new(
            "Lkotlin/collections/EmptyList;",
            Some("Ljava/lang/Object;"),
        ));
        hierarchy.get_class_mut("Lkotlin/collections/EmptyList;").unwrap()
            .interface_descriptors.push("Ljava/util/Collection;".to_owned());
        assert_eq!(elements(&heap, &hierarchy, Value::Object(empty)).unwrap(), Vec::<Value>::new());
    }

    #[test]
    fn weak_hash_map_capacity_constructor_and_map_operations_are_supported() {
        let mut heap = ManagedHeap::default();
        let map = Value::Object(heap.allocate_instance("Ljava/util/WeakHashMap;").unwrap());
        run(&mut heap, "Ljava/util/WeakHashMap;", "<init>", "(I)V", &[map, Value::Int(16)]);
        let key = Value::Object(heap.allocate_string("cache-key").unwrap());
        let value = Value::Object(heap.allocate_string("cached-value").unwrap());
        run(&mut heap, "Ljava/util/Map;", "put",
            "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;", &[map, key, value]);
        assert_eq!(run(&mut heap, "Ljava/util/Map;", "get",
            "(Ljava/lang/Object;)Ljava/lang/Object;", &[map, key]), Some(value));
        assert_eq!(run(&mut heap, "Ljava/util/Map;", "size", "()I", &[map]), Some(Value::Int(1)));
    }

    #[test]
    fn string_and_boxed_keys_compare_by_value_through_the_map_interface() {
        let mut heap = ManagedHeap::default();
        let map = Value::Object(heap.allocate_instance("Ljava/util/HashMap;").unwrap());
        let first = Value::Object(heap.allocate_string("best").unwrap());
        let again = Value::Object(heap.allocate_string("best").unwrap());
        let boxed = |heap: &mut ManagedHeap, value: i32| {
            let id = heap.allocate_instance("Ljava/lang/Integer;").unwrap();
            heap.set_instance_field(id, "value", Value::Int(value)).unwrap();
            Value::Object(id)
        };
        let put_proto = "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;";
        let get_proto = "(Ljava/lang/Object;)Ljava/lang/Object;";
        let score = boxed(&mut heap, 2048);
        run(&mut heap, "Ljava/util/Map;", "put", put_proto, &[map, first, score]);
        assert_eq!(run(&mut heap, "Ljava/util/Map;", "get", get_proto, &[map, again]), Some(score));
        let (seven, same_seven) = (boxed(&mut heap, 7), boxed(&mut heap, 7));
        run(&mut heap, "Ljava/util/HashMap;", "put", put_proto, &[map, seven, first]);
        assert_eq!(run(&mut heap, "Ljava/util/Map;", "get", get_proto, &[map, same_seven]), Some(first));
        assert_eq!(run(&mut heap, "Ljava/util/Map;", "size", "()I", &[map]), Some(Value::Int(2)));
    }

    #[test]
    fn sets_deduplicate_and_iterate_in_insertion_order() {
        let mut heap = ManagedHeap::default();
        let set = Value::Object(heap.allocate_instance("Ljava/util/HashSet;").unwrap());
        run(&mut heap, "Ljava/util/HashSet;", "<init>", "()V", &[set]);
        let words: Vec<Value> = ["z", "a", "z"].iter()
            .map(|word| Value::Object(heap.allocate_string(word).unwrap())).collect();
        let added: Vec<_> = words.iter()
            .map(|word| run(&mut heap, "Ljava/util/Set;", "add", "(Ljava/lang/Object;)Z", &[set, *word])).collect();
        assert_eq!(added, [Some(Value::Int(1)), Some(Value::Int(1)), Some(Value::Int(0))]);
        let iterator = run(&mut heap, "Ljava/lang/Iterable;", "iterator", "()Ljava/util/Iterator;", &[set])
            .unwrap().as_object().unwrap();
        assert_eq!(heap.get_instance_field(iterator, "__stride_arraylist_iterator_size").unwrap(), Value::Int(2));
        assert_eq!(heap.get_instance_field(iterator, "__stride_arraylist_iterator_entry_0").unwrap(), words[0]);
    }
    #[test]
    fn tree_map_get_and_iteration_use_natural_string_key_order() {
        let mut heap = ManagedHeap::default();
        let map = Value::Object(heap.allocate_instance("Ljava/util/TreeMap;").unwrap());
        let a = Value::Object(heap.allocate_string("a").unwrap());
        let z = Value::Object(heap.allocate_string("z").unwrap());
        let put_sig = "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;";
        let get_sig = "(Ljava/lang/Object;)Ljava/lang/Object;";
        run(&mut heap, "Ljava/util/TreeMap;", "put", put_sig, &[map, z, Value::Int(2)]);
        run(&mut heap, "Ljava/util/TreeMap;", "put", put_sig, &[map, a, Value::Int(1)]);
        assert_eq!(run(&mut heap, "Ljava/util/TreeMap;", "get", get_sig, &[map, z]), Some(Value::Int(2)));
        let pairs = entries(&heap, map.as_object().unwrap()).unwrap();
        assert_eq!(heap.get_string(pairs[0].0.as_object().unwrap()).unwrap(), "a");
        assert_eq!(heap.get_string(pairs[1].0.as_object().unwrap()).unwrap(), "z");
    }

    #[test]
    fn linked_hash_map_access_order_moves_read_entries_to_the_end() {
        let mut heap = ManagedHeap::default();
        let hierarchy = ClassHierarchy::new();
        let map = heap.allocate_instance("Ljava/util/LinkedHashMap;")
            .map_err(|e| format!("{:?}", e)).unwrap();
        // LinkedHashMap(16, 0.75f, true)
        let ap = [Value::Object(map), Value::Int(16), Value::Float(0.75), Value::Int(1)];
        assert!(super::invoke(&mut heap, &hierarchy, "Ljava/util/LinkedHashMap;",
            "<init>", "(IFZ)V", &ap).unwrap().is_some());
        let key = |heap: &mut ManagedHeap, text: &str| {
            Value::Object(heap.allocate_string(text).unwrap())
        };
        let mut put = |heap: &mut ManagedHeap, k: &str| {
            let arguments = [Value::Object(map), key(heap, k), Value::Int(1)];
            super::invoke(heap, &hierarchy, "Ljava/util/LinkedHashMap;",
                "put", "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;", &arguments).unwrap();
        };
        put(&mut heap, "a");
        put(&mut heap, "b");
        put(&mut heap, "c");
        // get("a") must move "a" to the most-recently-used position.
        let arguments = [Value::Object(map), key(&mut heap, "a")];
        super::invoke(&mut heap, &hierarchy, "Ljava/util/LinkedHashMap;",
            "get", "(Ljava/lang/Object;)Ljava/lang/Object;", &arguments).unwrap();
        let identity = |text: &str| format!("s{text}");
        for prefix in ["__stride_hashmap_order_"] {
            let a_order = heap.get_instance_field(map, &format!("{prefix}{}", identity("a"))).unwrap();
            let b_order = heap.get_instance_field(map, &format!("{prefix}{}", identity("b"))).unwrap();
            let c_order = heap.get_instance_field(map, &format!("{prefix}{}", identity("c"))).unwrap();
            let (Value::Int(a), Value::Int(b), Value::Int(c)) = (a_order, b_order, c_order) else {
                panic!("access orders must be ints");
            };
            assert!(a > b && a > c, "read entry 'a' must be the most recently used (a={a} b={b} c={c})");
        }
    }

}
