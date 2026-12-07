//! Managed `java.util.ArrayDeque` and `java.util.LinkedList` (deque and indexed-read subset).
//!
//! Elements live in per-index instance fields addressed from a movable head, so both ends are O(1).
//! Equality for `contains`/`remove(Object)` follows the same rules as the hashed collections (strings and
//! boxed primitives by value, other objects by identity). Methods outside the subset below are not handled
//! here and fall through to the normal unresolved-method diagnostics instead of pretending to work.
use crate::heap::ManagedHeap;
use crate::hierarchy::ClassHierarchy;
use crate::types::Value;

const HEAD: &str = "__stride_deque_head";
const SIZE: &str = "__stride_deque_size";
const ENTRY: &str = "__stride_deque_e_";
const MAX_ELEMENTS: i32 = 1_000_000;

fn heap_error(error: crate::heap::HeapError) -> String {
    format!("deque storage failed: {error:?}")
}

fn deque_class(hierarchy: &ClassHierarchy, class: &str) -> Option<bool> {
    let mut current = class;
    for _ in 0..16 {
        match current {
            "Ljava/util/ArrayDeque;" => return Some(false),
            "Ljava/util/LinkedList;" => return Some(true),
            _ => current = hierarchy.get_class(current)?.superclass_descriptor.as_deref()?,
        }
    }
    None
}

fn int_field(heap: &ManagedHeap, object: u32, field: &str) -> Result<i32, String> {
    if heap.has_instance_field(object, field).map_err(heap_error)? {
        Ok(heap.get_instance_field(object, field).map_err(heap_error)?.as_int())
    } else {
        Ok(0)
    }
}

fn slot(head: i32, index: i32) -> String {
    format!("{ENTRY}{}", head.wrapping_add(index))
}

fn push_back(heap: &mut ManagedHeap, object: u32, value: Value) -> Result<(), String> {
    let (head, size) = (int_field(heap, object, HEAD)?, int_field(heap, object, SIZE)?);
    if size >= MAX_ELEMENTS { return Err("java.lang.OutOfMemoryError: deque element limit reached".into()); }
    heap.set_instance_field(object, &slot(head, size), value).map_err(heap_error)?;
    heap.set_instance_field(object, SIZE, Value::Int(size + 1)).map_err(heap_error)
}

fn push_front(heap: &mut ManagedHeap, object: u32, value: Value) -> Result<(), String> {
    let (head, size) = (int_field(heap, object, HEAD)?, int_field(heap, object, SIZE)?);
    if size >= MAX_ELEMENTS { return Err("java.lang.OutOfMemoryError: deque element limit reached".into()); }
    let head = head.wrapping_sub(1);
    heap.set_instance_field(object, &slot(head, 0), value).map_err(heap_error)?;
    heap.set_instance_field(object, HEAD, Value::Int(head)).map_err(heap_error)?;
    heap.set_instance_field(object, SIZE, Value::Int(size + 1)).map_err(heap_error)
}

fn at(heap: &ManagedHeap, object: u32, index: i32) -> Result<Value, String> {
    let head = int_field(heap, object, HEAD)?;
    heap.get_instance_field(object, &slot(head, index)).map_err(heap_error)
}

fn pop_front(heap: &mut ManagedHeap, object: u32) -> Result<Option<Value>, String> {
    let (head, size) = (int_field(heap, object, HEAD)?, int_field(heap, object, SIZE)?);
    if size == 0 { return Ok(None); }
    let value = heap.remove_instance_field(object, &slot(head, 0)).map_err(heap_error)?.unwrap_or(Value::Null);
    heap.set_instance_field(object, HEAD, Value::Int(head.wrapping_add(1))).map_err(heap_error)?;
    heap.set_instance_field(object, SIZE, Value::Int(size - 1)).map_err(heap_error)?;
    Ok(Some(value))
}

fn pop_back(heap: &mut ManagedHeap, object: u32) -> Result<Option<Value>, String> {
    let (head, size) = (int_field(heap, object, HEAD)?, int_field(heap, object, SIZE)?);
    if size == 0 { return Ok(None); }
    let value = heap.remove_instance_field(object, &slot(head, size - 1)).map_err(heap_error)?.unwrap_or(Value::Null);
    heap.set_instance_field(object, SIZE, Value::Int(size - 1)).map_err(heap_error)?;
    Ok(Some(value))
}

fn items(heap: &ManagedHeap, object: u32) -> Result<Vec<Value>, String> {
    (0..int_field(heap, object, SIZE)?).map(|index| at(heap, object, index)).collect()
}

fn clear(heap: &mut ManagedHeap, object: u32) -> Result<(), String> {
    for field in heap.instance_field_names(object).map_err(heap_error)? {
        if field.starts_with(ENTRY) { heap.remove_instance_field(object, &field).map_err(heap_error)?; }
    }
    heap.set_instance_field(object, HEAD, Value::Int(0)).map_err(heap_error)?;
    heap.set_instance_field(object, SIZE, Value::Int(0)).map_err(heap_error)
}

fn index_of(heap: &ManagedHeap, object: u32, target: Value) -> Result<Option<i32>, String> {
    let wanted = crate::collections::equality_key(heap, target)?;
    for (index, value) in items(heap, object)?.into_iter().enumerate() {
        if crate::collections::equality_key(heap, value)? == wanted { return Ok(Some(index as i32)); }
    }
    Ok(None)
}

/// Executes a deque method. `Ok(None)` means the call is not handled here; the inner option is the
/// method's return value.
pub(crate) fn invoke(
    heap: &mut ManagedHeap,
    hierarchy: &ClassHierarchy,
    declared: &str,
    name: &str,
    prototype: &str,
    args: &[Value],
) -> Result<Option<Option<Value>>, String> {
    if !declared.starts_with("Ljava/") { return Ok(None); }
    let Some(receiver) = args.first().and_then(Value::as_object).filter(|id| *id != 0) else { return Ok(None) };
    let Ok(object) = heap.get(receiver) else { return Ok(None) };
    let Some(allows_null) = deque_class(hierarchy, object.class_descriptor()) else { return Ok(None) };
    let argument = |index: usize| args.get(index).copied().ok_or_else(|| format!("{name}{prototype} is missing argument {index}"));
    let checked = |value: Value| -> Result<Value, String> {
        if !allows_null && matches!(value, Value::Null | Value::Object(0)) {
            Err("java.lang.NullPointerException: ArrayDeque does not permit null elements".into())
        } else { Ok(value) }
    };
    let no_such = || "java.util.NoSuchElementException".to_string();
    let boolean = |value: bool| Some(Some(Value::Int(i32::from(value))));
    let object_or_null = |value: Option<Value>| Some(Some(value.unwrap_or(Value::Object(0))));

    Ok(match (name, prototype) {
        ("<init>", "()V" | "(I)V") => { clear(heap, receiver)?; Some(None) }
        ("<init>", "(Ljava/util/Collection;)V") => {
            clear(heap, receiver)?;
            for item in crate::collections::elements(heap, hierarchy, argument(1)?)? { push_back(heap, receiver, checked(item)?)?; }
            Some(None)
        }
        ("addLast" | "addElement", "(Ljava/lang/Object;)V") => { push_back(heap, receiver, checked(argument(1)?)?)?; Some(None) }
        ("add" | "offer" | "offerLast", "(Ljava/lang/Object;)Z") => { push_back(heap, receiver, checked(argument(1)?)?)?; boolean(true) }
        ("addFirst" | "push", "(Ljava/lang/Object;)V") => { push_front(heap, receiver, checked(argument(1)?)?)?; Some(None) }
        ("offerFirst", "(Ljava/lang/Object;)Z") => { push_front(heap, receiver, checked(argument(1)?)?)?; boolean(true) }
        ("poll" | "pollFirst", "()Ljava/lang/Object;") => object_or_null(pop_front(heap, receiver)?),
        ("pollLast", "()Ljava/lang/Object;") => object_or_null(pop_back(heap, receiver)?),
        ("pop" | "remove" | "removeFirst", "()Ljava/lang/Object;") => Some(Some(pop_front(heap, receiver)?.ok_or_else(no_such)?)),
        ("removeLast", "()Ljava/lang/Object;") => Some(Some(pop_back(heap, receiver)?.ok_or_else(no_such)?)),
        ("peek" | "peekFirst", "()Ljava/lang/Object;") => {
            object_or_null(if int_field(heap, receiver, SIZE)? > 0 { Some(at(heap, receiver, 0)?) } else { None })
        }
        ("peekLast", "()Ljava/lang/Object;") => {
            let size = int_field(heap, receiver, SIZE)?;
            object_or_null(if size > 0 { Some(at(heap, receiver, size - 1)?) } else { None })
        }
        ("element" | "getFirst", "()Ljava/lang/Object;") => {
            if int_field(heap, receiver, SIZE)? == 0 { return Err(no_such()); }
            Some(Some(at(heap, receiver, 0)?))
        }
        ("getLast", "()Ljava/lang/Object;") => {
            let size = int_field(heap, receiver, SIZE)?;
            if size == 0 { return Err(no_such()); }
            Some(Some(at(heap, receiver, size - 1)?))
        }
        ("get", "(I)Ljava/lang/Object;") if allows_null => {
            let (index, size) = (argument(1)?.as_int(), int_field(heap, receiver, SIZE)?);
            if index < 0 || index >= size {
                return Err(format!("java.lang.IndexOutOfBoundsException: Index: {index}, Size: {size}"));
            }
            Some(Some(at(heap, receiver, index)?))
        }
        ("size", "()I") => Some(Some(Value::Int(int_field(heap, receiver, SIZE)?))),
        ("isEmpty", "()Z") => boolean(int_field(heap, receiver, SIZE)? == 0),
        ("clear", "()V") => { clear(heap, receiver)?; Some(None) }
        ("contains", "(Ljava/lang/Object;)Z") => boolean(index_of(heap, receiver, argument(1)?)?.is_some()),
        ("remove" | "removeFirstOccurrence", "(Ljava/lang/Object;)Z") => {
            let Some(found) = index_of(heap, receiver, argument(1)?)? else { return Ok(Some(boolean(false).flatten().map(Some).unwrap_or(None))); };
            let mut remaining = items(heap, receiver)?;
            remaining.remove(found as usize);
            clear(heap, receiver)?;
            for item in remaining { push_back(heap, receiver, item)?; }
            boolean(true)
        }
        ("iterator", "()Ljava/util/Iterator;") => Some(Some(crate::collections::iterator(heap, &items(heap, receiver)?)?)),
        ("descendingIterator", "()Ljava/util/Iterator;") => {
            let mut reversed = items(heap, receiver)?;
            reversed.reverse();
            Some(Some(crate::collections::iterator(heap, &reversed)?))
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (ManagedHeap, ClassHierarchy, u32) {
        let mut heap = ManagedHeap::default();
        let hierarchy = ClassHierarchy::default();
        let deque = heap.allocate_instance("Ljava/util/ArrayDeque;").unwrap();
        (heap, hierarchy, deque)
    }
    const OBJ: &str = "()Ljava/lang/Object;";

    fn call(heap: &mut ManagedHeap, hierarchy: &ClassHierarchy, deque: u32, name: &str, proto: &str, extra: &[Value]) -> Option<Option<Value>> {
        let mut args = vec![Value::Object(deque)];
        args.extend_from_slice(extra);
        invoke(heap, hierarchy, "Ljava/util/ArrayDeque;", name, proto, &args).unwrap()
    }

    #[test]
    fn works_as_queue_stack_and_deque() {
        let (mut heap, hierarchy, deque) = fixture();
        call(&mut heap, &hierarchy, deque, "<init>", "()V", &[]);
        for n in 1..=3 { call(&mut heap, &hierarchy, deque, "addLast", "(Ljava/lang/Object;)V", &[Value::Int(n)]); }
        call(&mut heap, &hierarchy, deque, "push", "(Ljava/lang/Object;)V", &[Value::Int(0)]);
        assert_eq!(call(&mut heap, &hierarchy, deque, "size", "()I", &[]), Some(Some(Value::Int(4))));
        assert_eq!(call(&mut heap, &hierarchy, deque, "peekFirst", OBJ, &[]), Some(Some(Value::Int(0))));
        assert_eq!(call(&mut heap, &hierarchy, deque, "pollLast", OBJ, &[]), Some(Some(Value::Int(3))));
        assert_eq!(call(&mut heap, &hierarchy, deque, "pop", OBJ, &[]), Some(Some(Value::Int(0))));
        assert_eq!(call(&mut heap, &hierarchy, deque, "poll", OBJ, &[]), Some(Some(Value::Int(1))));
        assert_eq!(call(&mut heap, &hierarchy, deque, "poll", OBJ, &[]), Some(Some(Value::Int(2))));
        assert_eq!(call(&mut heap, &hierarchy, deque, "poll", OBJ, &[]), Some(Some(Value::Object(0))), "empty poll is null");
        assert_eq!(call(&mut heap, &hierarchy, deque, "isEmpty", "()Z", &[]), Some(Some(Value::Int(1))));
    }

    #[test]
    fn empty_removal_and_null_elements_are_rejected_like_the_jdk() {
        let (mut heap, hierarchy, deque) = fixture();
        let error = invoke(&mut heap, &hierarchy, "Ljava/util/ArrayDeque;", "removeFirst", OBJ, &[Value::Object(deque)]).unwrap_err();
        assert!(error.contains("NoSuchElementException"));
        let error = invoke(&mut heap, &hierarchy, "Ljava/util/ArrayDeque;", "add", "(Ljava/lang/Object;)Z", &[Value::Object(deque), Value::Null]).unwrap_err();
        assert!(error.contains("NullPointerException"));
    }

    #[test]
    fn contains_remove_and_iteration_follow_deque_order() {
        let (mut heap, hierarchy, deque) = fixture();
        let a = Value::Object(heap.allocate_string("a").unwrap());
        let b = Value::Object(heap.allocate_string("b").unwrap());
        call(&mut heap, &hierarchy, deque, "addLast", "(Ljava/lang/Object;)V", &[a]);
        call(&mut heap, &hierarchy, deque, "addFirst", "(Ljava/lang/Object;)V", &[b]);
        let lookup = Value::Object(heap.allocate_string("a").unwrap());
        assert_eq!(call(&mut heap, &hierarchy, deque, "contains", "(Ljava/lang/Object;)Z", &[lookup]), Some(Some(Value::Int(1))));
        assert_eq!(call(&mut heap, &hierarchy, deque, "remove", "(Ljava/lang/Object;)Z", &[lookup]), Some(Some(Value::Int(1))));
        assert_eq!(call(&mut heap, &hierarchy, deque, "size", "()I", &[]), Some(Some(Value::Int(1))));
        assert_eq!(call(&mut heap, &hierarchy, deque, "peekFirst", OBJ, &[]), Some(Some(b)));
    }
}
