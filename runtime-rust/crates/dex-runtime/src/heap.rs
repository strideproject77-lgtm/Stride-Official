//! Managed Heap, Objects, Arrays, Strings, and Mark-Sweep Garbage Collection.

use std::collections::{HashMap, HashSet};
use crate::types::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeapError {
    NullPointer,
    InvalidHandle(u32),
    ArrayIndexOutOfBounds { index: i32, length: usize },
    NegativeArraySize(i32),
    OutOfMemory { requested: usize, available: usize },
    TypeMismatch { expected: String, actual: String },
    FieldNotFound(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct InstanceObject {
    pub class_descriptor: String,
    pub fields: HashMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ArrayObject {
    pub element_descriptor: String,
    pub elements: ArrayElements,
}

/// Array storage. Integral primitive arrays (`[Z [B [C [S [I`) are stored as
/// packed `i32`, 4 bytes per element instead of a 16-byte `Value`, because a
/// full-screen software `Bitmap` is a multi-million element `int[]`.
#[derive(Debug, Clone, PartialEq)]
pub enum ArrayElements {
    Values(Vec<Value>),
    Ints(Vec<i32>),
}

impl ArrayElements {
    pub fn len(&self) -> usize {
        match self {
            Self::Values(values) => values.len(),
            Self::Ints(ints) => ints.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, index: usize) -> Option<Value> {
        match self {
            Self::Values(values) => values.get(index).copied(),
            Self::Ints(ints) => ints.get(index).map(|value| Value::Int(*value)),
        }
    }

    /// Stores a value; integral arrays keep only its integer payload.
    pub fn set(&mut self, index: usize, value: Value) {
        match self {
            Self::Values(values) => values[index] = value,
            Self::Ints(ints) => ints[index] = value.as_int(),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = Value> + '_ {
        (0..self.len()).filter_map(|index| self.get(index))
    }

    /// Mutable packed pixels/bytes, when this is an integral primitive array.
    pub fn as_ints_mut(&mut self) -> Option<&mut [i32]> {
        match self {
            Self::Ints(ints) => Some(ints),
            Self::Values(_) => None,
        }
    }

    /// Packed integral elements as a read-only slice (no per-element Value conversion).
    pub fn as_ints(&self) -> Option<&[i32]> {
        match self {
            Self::Ints(ints) => Some(ints),
            Self::Values(_) => None,
        }
    }

    pub fn bytes_per_element(descriptor: &str) -> usize {
        if Self::is_packed(descriptor) { 4 } else { 16 }
    }

    pub fn is_packed(descriptor: &str) -> bool {
        matches!(descriptor, "[Z" | "[B" | "[C" | "[S" | "[I")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct StringObject {
    pub content: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum HeapObject {
    Instance(InstanceObject),
    Array(ArrayObject),
    String(StringObject),
}

impl HeapObject {
    pub fn class_descriptor(&self) -> &str {
        match self {
            HeapObject::Instance(inst) => &inst.class_descriptor,
            HeapObject::Array(arr) => &arr.element_descriptor,
            HeapObject::String(_) => "Ljava/lang/String;",
        }
    }

    pub fn approximate_size(&self) -> usize {
        match self {
            HeapObject::Instance(inst) => {
                32 + inst.fields.len() * (24 + 16)
            }
            HeapObject::Array(arr) => {
                32 + arr.elements.len() * ArrayElements::bytes_per_element(&arr.element_descriptor)
            }
            HeapObject::String(str_obj) => {
                32 + str_obj.content.len()
            }
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GcReport {
    pub collections_performed: usize,
    pub objects_before: usize,
    pub objects_after: usize,
    pub bytes_reclaimed: usize,
}

/// A bounded managed heap suitable for iOS memory-constrained environments.
/// Implements root-tracing and mark-sweep garbage collection.
#[derive(Debug, Clone)]
pub struct ManagedHeap {
    objects: HashMap<u32, HeapObject>,
    next_id: u32,
    allocated_bytes: usize,
    max_heap_bytes: usize,
    gc_runs: usize,
    total_reclaimed_bytes: usize,
    interned_strings: HashMap<String, u32>,
}

impl Default for ManagedHeap {
    fn default() -> Self {
        // Real Android games routinely allocate full-resolution software bitmaps.
        // 64 MiB was too restrictive after DEX/classes/resources had already been
        // materialized (2048 needed another ~16 MiB for its initial canvas).
        // Keep a bounded per-process ceiling while leaving room for those surfaces.
        Self::new(96 * 1024 * 1024)
    }
}

impl ManagedHeap {
    pub fn new(max_heap_bytes: usize) -> Self {
        Self {
            objects: HashMap::new(),
            next_id: 1, // 0 is reserved for NULL
            allocated_bytes: 0,
            max_heap_bytes,
            gc_runs: 0,
            total_reclaimed_bytes: 0,
            interned_strings: HashMap::new(),
        }
    }

    pub fn object_count(&self) -> usize {
        self.objects.len()
    }

    /// Returns handles for managed instances so framework subsystems can
    /// drain pending Canvas/Drawable work without exposing heap internals.
    pub fn instance_ids(&self) -> Vec<u32> {
        self.objects.iter().filter_map(|(id, object)| {
            matches!(object, HeapObject::Instance(_)).then_some(*id)
        }).collect()
    }

    /// Iterates live instances in place, without materializing a handle Vec.
    /// Per-frame drains (offscreen Canvas flush) must not allocate a fresh
    /// full-heap vector on every display-link tick.
    pub fn instances(&self) -> impl Iterator<Item = u32> + '_ {
        self.objects.iter().filter_map(|(id, object)| {
            matches!(object, HeapObject::Instance(_)).then_some(*id)
        })
    }

    pub fn allocated_bytes(&self) -> usize {
        self.allocated_bytes
    }

    pub fn max_heap_bytes(&self) -> usize {
        self.max_heap_bytes
    }

    pub fn gc_runs(&self) -> usize {
        self.gc_runs
    }

    pub fn contains(&self, id: u32) -> bool {
        if id == 0 {
            false
        } else {
            self.objects.contains_key(&id)
        }
    }

    pub fn get(&self, id: u32) -> Result<&HeapObject, HeapError> {
        if id == 0 {
            return Err(HeapError::NullPointer);
        }
        self.objects.get(&id).ok_or(HeapError::InvalidHandle(id))
    }

    pub fn get_mut(&mut self, id: u32) -> Result<&mut HeapObject, HeapError> {
        if id == 0 {
            return Err(HeapError::NullPointer);
        }
        self.objects.get_mut(&id).ok_or(HeapError::InvalidHandle(id))
    }

    fn check_and_record_alloc(&mut self, size: usize) -> Result<(), HeapError> {
        if self.allocated_bytes.saturating_add(size) > self.max_heap_bytes {
            return Err(HeapError::OutOfMemory {
                requested: size,
                available: self.max_heap_bytes.saturating_sub(self.allocated_bytes),
            });
        }
        self.allocated_bytes += size;
        Ok(())
    }

    fn next_handle(&mut self) -> Result<u32, HeapError> {
        let handle = self.next_id;
        self.next_id = self.next_id.checked_add(1).ok_or(HeapError::OutOfMemory {
            requested: 1,
            available: 0,
        })?;
        Ok(handle)
    }

    // --- Instance Allocation and Field Access ---

    pub fn allocate_instance(&mut self, class_descriptor: &str) -> Result<u32, HeapError> {
        let obj = HeapObject::Instance(InstanceObject {
            class_descriptor: class_descriptor.to_owned(),
            fields: HashMap::new(),
        });
        let size = obj.approximate_size();
        self.check_and_record_alloc(size)?;
        let id = self.next_handle()?;
        self.objects.insert(id, obj);
        Ok(id)
    }

    pub fn get_instance_field(&self, object_id: u32, field_name: &str) -> Result<Value, HeapError> {
        let obj = self.get(object_id)?;
        match obj {
            HeapObject::Instance(inst) => {
                Ok(inst.fields.get(field_name).copied().unwrap_or(Value::Int(0)))
            }
            _ => Err(HeapError::TypeMismatch {
                expected: "InstanceObject".into(),
                actual: obj.class_descriptor().into(),
            }),
        }
    }

    /// Check whether an instance explicitly contains a field.
    ///
    /// Unlike get_instance_field(), this distinguishes a missing field from a
    /// field whose value is the valid default integer zero.
    pub fn has_instance_field(&self, object_id: u32, field_name: &str) -> Result<bool, HeapError> {
        let obj = self.get(object_id)?;
        match obj {
            HeapObject::Instance(inst) => Ok(inst.fields.contains_key(field_name)),
            _ => Err(HeapError::TypeMismatch {
                expected: "InstanceObject".into(),
                actual: obj.class_descriptor().into(),
            }),
        }
    }


    /// Remove one explicitly stored instance field and return its previous value.
    pub fn remove_instance_field(&mut self, object_id: u32, field_name: &str) -> Result<Option<Value>, HeapError> {
        let obj = self.get_mut(object_id)?;
        match obj {
            HeapObject::Instance(inst) => Ok(inst.fields.remove(field_name)),
            _ => Err(HeapError::TypeMismatch {
                expected: "InstanceObject".into(),
                actual: obj.class_descriptor().into(),
            }),
        }
    }

    /// Return stable, sorted field names for bounded runtime metadata operations.
    pub fn instance_field_names(&self, object_id: u32) -> Result<Vec<String>, HeapError> {
        let obj = self.get(object_id)?;
        match obj {
            HeapObject::Instance(inst) => {
                let mut names: Vec<String> = inst.fields.keys().cloned().collect();
                names.sort_unstable();
                Ok(names)
            }
            _ => Err(HeapError::TypeMismatch {
                expected: "InstanceObject".into(),
                actual: obj.class_descriptor().into(),
            }),
        }
    }

    pub fn set_instance_field(&mut self, object_id: u32, field_name: &str, value: Value) -> Result<(), HeapError> {
        // Never allow a dangling object handle into the object graph: GC traces
        // these values as strong edges, and reads must not expose reclaimed IDs.
        if let Value::Object(referenced_id) = value {
            if referenced_id != 0 && !self.contains(referenced_id) {
                return Err(HeapError::InvalidHandle(referenced_id));
            }
        }
        let obj = self.get_mut(object_id)?;
        match obj {
            HeapObject::Instance(inst) => {
                // Overwrite in place; only a first write allocates the key.
                if let Some(slot) = inst.fields.get_mut(field_name) {
                    *slot = value;
                } else {
                    inst.fields.insert(field_name.to_owned(), value);
                }
                Ok(())
            }
            _ => Err(HeapError::TypeMismatch {
                expected: "InstanceObject".into(),
                actual: obj.class_descriptor().into(),
            }),
        }
    }

    // --- Array Allocation and Operations ---

    pub fn allocate_array(&mut self, element_descriptor: &str, length: i32) -> Result<u32, HeapError> {
        if length < 0 {
            return Err(HeapError::NegativeArraySize(length));
        }
        let ulen = length as usize;
        // Reject oversized arrays before allocating their backing Vec. Building
        // the Vec first could exhaust the host process even though the managed
        // heap has a strict memory limit.
        let requested = ulen.checked_mul(ArrayElements::bytes_per_element(element_descriptor)).and_then(|bytes| bytes.checked_add(32))
            .ok_or(HeapError::OutOfMemory { requested: usize::MAX, available: self.max_heap_bytes.saturating_sub(self.allocated_bytes) })?;
        let available = self.max_heap_bytes.saturating_sub(self.allocated_bytes);
        if requested > available {
            return Err(HeapError::OutOfMemory { requested, available });
        }

        // The descriptor passed here is the *array* descriptor (for example
        // [I or [Ljava/lang/String;), not just the component type. Primitive
        // arrays must be zero-initialized; only reference arrays default to null.
        let default_val = match element_descriptor {
            "[Z" | "[B" | "[C" | "[S" | "[I" => Value::Int(0),
            "[J" => Value::Long(0),
            "[F" => Value::Float(0.0),
            "[D" => Value::Double(0.0),
            _ => Value::Null,
        };
        let elements = if ArrayElements::is_packed(element_descriptor) {
            ArrayElements::Ints(vec![0; ulen])
        } else {
            ArrayElements::Values(vec![default_val; ulen])
        };
        let obj = HeapObject::Array(ArrayObject {
            element_descriptor: element_descriptor.to_owned(),
            elements,
        });
        self.check_and_record_alloc(requested)?;
        let id = self.next_handle()?;
        self.objects.insert(id, obj);
        Ok(id)
    }

    pub fn array_length(&self, array_id: u32) -> Result<usize, HeapError> {
        let obj = self.get(array_id)?;
        match obj {
            HeapObject::Array(arr) => Ok(arr.elements.len()),
            _ => Err(HeapError::TypeMismatch {
                expected: "ArrayObject".into(),
                actual: obj.class_descriptor().into(),
            }),
        }
    }

    pub fn get_array_element(&self, array_id: u32, index: i32) -> Result<Value, HeapError> {
        let obj = self.get(array_id)?;
        match obj {
            HeapObject::Array(arr) => {
                if index < 0 || (index as usize) >= arr.elements.len() {
                    return Err(HeapError::ArrayIndexOutOfBounds {
                        index,
                        length: arr.elements.len(),
                    });
                }
                Ok(arr.elements.get(index as usize).expect("array bounds checked above"))
            }
            _ => Err(HeapError::TypeMismatch {
                expected: "ArrayObject".into(),
                actual: obj.class_descriptor().into(),
            }),
        }
    }

    pub fn set_array_element(&mut self, array_id: u32, index: i32, value: Value) -> Result<(), HeapError> {
        let array_len = match self.get(array_id)? {
            HeapObject::Array(arr) => arr.elements.len(),
            other => return Err(HeapError::TypeMismatch {
                expected: "ArrayObject".into(),
                actual: other.class_descriptor().into(),
            }),
        };
        if index < 0 || (index as usize) >= array_len {
            return Err(HeapError::ArrayIndexOutOfBounds { index, length: array_len });
        }
        // Validate reference edges before mutating the array so failed writes
        // leave the previous element intact.
        if let Value::Object(referenced_id) = value {
            if referenced_id != 0 && !self.contains(referenced_id) {
                return Err(HeapError::InvalidHandle(referenced_id));
            }
        }
        let HeapObject::Array(arr) = self.get_mut(array_id)? else { unreachable!("array type checked above") };
        arr.elements.set(index as usize, value);
        Ok(())
    }

    // --- String Allocation and Operations ---

    pub fn allocate_string(&mut self, content: &str) -> Result<u32, HeapError> {
        let obj = HeapObject::String(StringObject {
            content: content.to_owned(),
        });
        let size = obj.approximate_size();
        self.check_and_record_alloc(size)?;
        let id = self.next_handle()?;
        self.objects.insert(id, obj);
        Ok(id)
    }

    /// Replaces the text of a string that is still being constructed
    /// (`new String(...)` allocates an empty string and `<init>` fills it in).
    pub fn set_string_content(&mut self, string_id: u32, content: &str) -> Result<(), HeapError> {
        match self.get_mut(string_id)? {
            HeapObject::String(string) => {
                string.content = content.to_owned();
                Ok(())
            }
            other => Err(HeapError::TypeMismatch {
                expected: "StringObject".into(),
                actual: other.class_descriptor().into(),
            }),
        }
    }

    pub fn get_string(&self, string_id: u32) -> Result<&str, HeapError> {
        let obj = self.get(string_id)?;
        match obj {
            HeapObject::String(s) => Ok(&s.content),
            _ => Err(HeapError::TypeMismatch {
                expected: "StringObject".into(),
                actual: obj.class_descriptor().into(),
            }),
        }
    }

    pub fn intern_string(&mut self, content: &str) -> Result<u32, HeapError> {
        if let Some(&existing_id) = self.interned_strings.get(content) {
            if self.objects.contains_key(&existing_id) {
                return Ok(existing_id);
            }
        }
        let id = self.allocate_string(content)?;
        self.interned_strings.insert(content.to_owned(), id);
        Ok(id)
    }

    pub fn string_length(&self, string_id: u32) -> Result<usize, HeapError> {
        let text = self.get_string(string_id)?;
        Ok(text.chars().count())
    }

    pub fn concat_strings(&mut self, id1: u32, id2: u32) -> Result<u32, HeapError> {
        let s1 = self.get_string(id1)?.to_owned();
        let s2 = self.get_string(id2)?.to_owned();
        let combined = format!("{}{}", s1, s2);
        self.allocate_string(&combined)
    }

    pub fn substring(&mut self, string_id: u32, start: usize, end: usize) -> Result<u32, HeapError> {
        let text = self.get_string(string_id)?.to_owned();
        let chars: Vec<char> = text.chars().collect();
        if start > chars.len() || end > chars.len() || start > end {
            return Err(HeapError::ArrayIndexOutOfBounds {
                index: start as i32,
                length: chars.len(),
            });
        }
        let sub: String = chars[start..end].iter().collect();
        self.allocate_string(&sub)
    }

    pub fn array_copy(
        &mut self,
        src_id: u32,
        src_pos: i32,
        dst_id: u32,
        dst_pos: i32,
        length: i32,
    ) -> Result<(), HeapError> {
        if length < 0 {
            return Err(HeapError::NegativeArraySize(length));
        }
        // Validate both array references and ranges even for a zero-length
        // copy, matching System.arraycopy's argument-validation behavior.
        let src_len = self.array_length(src_id)?;
        let dst_len = self.array_length(dst_id)?;
        let src_end = (src_pos as usize).checked_add(length as usize);
        let dst_end = (dst_pos as usize).checked_add(length as usize);
        if src_pos < 0 || src_end.is_none_or(|end| end > src_len) {
            return Err(HeapError::ArrayIndexOutOfBounds { index: src_pos, length: src_len });
        }
        if dst_pos < 0 || dst_end.is_none_or(|end| end > dst_len) {
            return Err(HeapError::ArrayIndexOutOfBounds { index: dst_pos, length: dst_len });
        }
        if length == 0 {
            return Ok(());
        }

        let mut copied_vals = Vec::with_capacity(length as usize);
        for i in 0..length {
            let v = self.get_array_element(src_id, src_pos + i)?;
            copied_vals.push(v);
        }
        for (i, v) in copied_vals.into_iter().enumerate() {
            self.set_array_element(dst_id, dst_pos + i as i32, v)?;
        }
        Ok(())
    }

    pub fn allocate_byte_array(&mut self, bytes: &[u8]) -> Result<u32, HeapError> {
        let id = self.allocate_array("[B", bytes.len() as i32)?;
        for (i, &b) in bytes.iter().enumerate() {
            self.set_array_element(id, i as i32, Value::Int(b as i8 as i32))?;
        }
        Ok(id)
    }

    pub fn get_byte_array(&self, array_id: u32) -> Result<Vec<u8>, HeapError> {
        let len = self.array_length(array_id)?;
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            let v = self.get_array_element(array_id, i as i32)?;
            out.push(v.as_int() as u8);
        }
        Ok(out)
    }

    pub fn identity_hash_code(&self, id: u32) -> i32 {
        if id == 0 {
            return 0;
        }
        let mut h = id.wrapping_mul(0x9e3779b9);
        h ^= h >> 16;
        h as i32
    }

    // --- Real Mark-Sweep Garbage Collection ---

    pub fn collect_garbage(&mut self, roots: &[u32]) -> GcReport {
        let before_count = self.objects.len();

        // Public mutable object access is retained for runtime subsystems, so
        // collection also repairs stale edges inserted outside the checked
        // field/array setters. A dangling edge must never be returned later
        // from a still-live owner as if it were a valid jobject.
        let live_ids: HashSet<u32> = self.objects.keys().copied().collect();
        let clear_stale_edge = |value: &mut Value| {
            if let Value::Object(referenced_id) = *value {
                if referenced_id != 0 && !live_ids.contains(&referenced_id) {
                    *value = Value::Null;
                }
            }
        };
        for object in self.objects.values_mut() {
            match object {
                HeapObject::Instance(instance) => {
                    for value in instance.fields.values_mut() {
                        clear_stale_edge(value);
                    }
                }
                HeapObject::Array(array) => {
                    if let ArrayElements::Values(values) = &mut array.elements {
                        for value in values.iter_mut() {
                            clear_stale_edge(value);
                        }
                    }
                }
                HeapObject::String(_) => {}
            }
        }

        let mut marked = HashSet::new();
        let mut queue = Vec::new();

        for &root in roots {
            if root != 0 && self.objects.contains_key(&root) && marked.insert(root) {
                queue.push(root);
            }
        }

        while let Some(current_id) = queue.pop() {
            if let Some(obj) = self.objects.get(&current_id) {
                match obj {
                    HeapObject::Instance(inst) => {
                        for val in inst.fields.values() {
                            if let Some(child_id) = val.as_object() {
                                if child_id != 0 && self.objects.contains_key(&child_id) && marked.insert(child_id) {
                                    queue.push(child_id);
                                }
                            }
                        }
                    }
                    HeapObject::Array(arr) => {
                        for val in arr.elements.iter() {
                            if let Some(child_id) = val.as_object() {
                                if child_id != 0 && self.objects.contains_key(&child_id) && marked.insert(child_id) {
                                    queue.push(child_id);
                                }
                            }
                        }
                    }
                    HeapObject::String(_) => {}
                }
            }
        }

        let mut reclaimed_bytes = 0usize;
        let mut to_remove = Vec::new();

        for (&id, obj) in &self.objects {
            if !marked.contains(&id) {
                to_remove.push((id, obj.approximate_size()));
            }
        }

        for (id, size) in to_remove {
            self.objects.remove(&id);
            reclaimed_bytes += size;
            self.allocated_bytes = self.allocated_bytes.saturating_sub(size);
        }

        // Interned strings are not GC roots. Remove cache entries whose
        // referents were reclaimed so the intern table does not grow forever
        // with stale handles from short-lived strings.
        let live_objects = &self.objects;
        self.interned_strings.retain(|_, object_id| live_objects.contains_key(object_id));

        self.gc_runs += 1;
        self.total_reclaimed_bytes += reclaimed_bytes;

        GcReport {
            collections_performed: self.gc_runs,
            objects_before: before_count,
            objects_after: self.objects.len(),
            bytes_reclaimed: reclaimed_bytes,
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_field_presence_distinguishes_missing_zero_and_null_values() {
        let mut heap = ManagedHeap::default();
        let object = heap.allocate_instance("Lfixture/Fields;").unwrap();
        assert!(!heap.has_instance_field(object, "missing").unwrap());
        heap.set_instance_field(object, "zero", Value::Int(0)).unwrap();
        heap.set_instance_field(object, "null", Value::Null).unwrap();
        assert!(heap.has_instance_field(object, "zero").unwrap());
        assert!(heap.has_instance_field(object, "null").unwrap());
        assert!(!heap.has_instance_field(object, "stillMissing").unwrap());
    }


    #[test]
    fn default_heap_can_allocate_full_resolution_2048_canvas_buffer() {
        let mut heap = ManagedHeap::default();
        let pixel_count = 4_112_792; // 16,451,168 bytes, as reported by the 2048 runtime log
        let pixels = heap.allocate_array("[I", pixel_count).unwrap();
        assert_eq!(heap.array_length(pixels).unwrap(), pixel_count as usize);
        assert!(heap.max_heap_bytes() >= 96 * 1024 * 1024);
    }

    #[test]
    fn instance_fields_can_be_removed_and_enumerated_deterministically() {
        let mut heap = ManagedHeap::default();
        let object = heap.allocate_instance("Lfixture/Bundle;").unwrap();
        heap.set_instance_field(object, "mStrideExtra:z", Value::Int(1)).unwrap();
        heap.set_instance_field(object, "mStrideExtra:a", Value::Int(2)).unwrap();
        assert_eq!(heap.instance_field_names(object).unwrap(), vec!["mStrideExtra:a", "mStrideExtra:z"]);
        assert_eq!(heap.remove_instance_field(object, "mStrideExtra:z").unwrap(), Some(Value::Int(1)));
        assert!(!heap.has_instance_field(object, "mStrideExtra:z").unwrap());
        assert_eq!(heap.remove_instance_field(object, "missing").unwrap(), None);
    }

    #[test]
    fn heap_allocates_and_reclaims_dead_objects() {
        let mut heap = ManagedHeap::new(1024 * 1024);
        let s1 = heap.allocate_string("Str1").unwrap();
        let s2 = heap.allocate_string("Str2").unwrap();
        let arr = heap.allocate_array("[I", 3).unwrap();
        let inst = heap.allocate_instance("Ltest/Foo;").unwrap();

        heap.set_instance_field(inst, "ref", Value::Object(s1)).unwrap();

        // GC with root = inst
        let report = heap.collect_garbage(&[inst]);
        assert_eq!(report.objects_before, 4);
        assert_eq!(report.objects_after, 2); // inst and s1 survive
        assert!(heap.contains(inst));
        assert!(heap.contains(s1));
        assert!(!heap.contains(s2));
        assert!(!heap.contains(arr));
    }

    #[test]
    fn instance_fields_reject_dangling_object_references_without_mutation() {
        let mut heap = ManagedHeap::new(4096);
        let owner = heap.allocate_instance("Ltest/Owner;").unwrap();
        let child = heap.allocate_string("live-child").unwrap();
        heap.set_instance_field(owner, "child", Value::Object(child)).unwrap();

        assert_eq!(
            heap.set_instance_field(owner, "bad", Value::Object(999)),
            Err(HeapError::InvalidHandle(999))
        );
        assert_eq!(heap.get_instance_field(owner, "bad").unwrap(), Value::Int(0));

        let report = heap.collect_garbage(&[owner]);
        assert_eq!(report.objects_after, 2);
        assert!(heap.contains(child));
    }

    #[test]
    fn reference_arrays_reject_dangling_handles_and_keep_live_edges() {
        let mut heap = ManagedHeap::new(4096);
        let array = heap.allocate_array("[Ljava/lang/Object;", 1).unwrap();
        let child = heap.allocate_string("array-child").unwrap();
        heap.set_array_element(array, 0, Value::Object(child)).unwrap();

        assert_eq!(
            heap.set_array_element(array, 0, Value::Object(999)),
            Err(HeapError::InvalidHandle(999))
        );
        assert_eq!(heap.get_array_element(array, 0).unwrap(), Value::Object(child));

        let report = heap.collect_garbage(&[array]);
        assert_eq!(report.objects_after, 2);
        assert!(heap.contains(child));
    }

    #[test]
    fn collection_repairs_dangling_edges_and_preserves_cyclic_live_graphs() {
        let mut heap = ManagedHeap::new(4096);
        let owner = heap.allocate_instance("Ltest/Owner;").unwrap();
        let links = heap.allocate_array("[Ljava/lang/Object;", 3).unwrap();
        let child = heap.allocate_string("reachable-through-array").unwrap();

        // Build a valid owner -> array -> child graph with a back-edge cycle.
        heap.set_instance_field(owner, "links", Value::Object(links)).unwrap();
        heap.set_array_element(links, 0, Value::Object(child)).unwrap();
        heap.set_array_element(links, 1, Value::Object(owner)).unwrap();

        // Exercise the public mutable escape hatch: invalid references can
        // bypass the checked setters, so GC must sanitize them before tracing.
        if let HeapObject::Instance(instance) = heap.get_mut(owner).unwrap() {
            instance.fields.insert("stale".into(), Value::Object(999));
        }
        if let HeapObject::Array(array) = heap.get_mut(links).unwrap() {
            array.elements.set(2, Value::Object(1000));
        }

        let report = heap.collect_garbage(&[owner]);
        assert_eq!(report.objects_after, 3);
        assert!(heap.contains(owner));
        assert!(heap.contains(links));
        assert!(heap.contains(child));
        assert_eq!(heap.get_instance_field(owner, "stale").unwrap(), Value::Null);
        assert_eq!(heap.get_array_element(links, 2).unwrap(), Value::Null);
        assert_eq!(heap.get_array_element(links, 1).unwrap(), Value::Object(owner));
    }

    #[test]
    fn oversized_array_is_rejected_before_backing_storage_allocation() {
        let mut heap = ManagedHeap::new(64);
        let error = heap.allocate_array("[I", i32::MAX).unwrap_err();
        assert!(matches!(error, HeapError::OutOfMemory { .. }));
        assert_eq!(heap.object_count(), 0);
        assert_eq!(heap.allocated_bytes(), 0);
    }

    #[test]
    fn zero_length_array_copy_still_validates_references_and_positions() {
        let mut heap = ManagedHeap::new(1024);
        let array = heap.allocate_array("[I", 2).unwrap();

        assert!(matches!(
            heap.array_copy(999, 0, array, 0, 0),
            Err(HeapError::InvalidHandle(999))
        ));
        assert!(matches!(
            heap.array_copy(array, 3, array, 0, 0),
            Err(HeapError::ArrayIndexOutOfBounds { .. })
        ));
        heap.array_copy(array, 2, array, 2, 0).unwrap();
    }

    #[test]
    fn heap_enforces_array_bounds() {
        let mut heap = ManagedHeap::new(1024 * 1024);
        let arr = heap.allocate_array("[I", 2).unwrap();
        assert_eq!(heap.array_length(arr).unwrap(), 2);
        assert!(matches!(
            heap.get_array_element(arr, 5),
            Err(HeapError::ArrayIndexOutOfBounds { .. })
        ));
    }

    #[test]
    fn heap_string_interning_and_array_copy() {
        let mut heap = ManagedHeap::new(1024 * 1024);
        let id1 = heap.intern_string("hello").unwrap();
        let id2 = heap.intern_string("hello").unwrap();
        assert_eq!(id1, id2); // Same interned string handle

        let id3 = heap.intern_string(" world").unwrap();
        let cat = heap.concat_strings(id1, id3).unwrap();
        assert_eq!(heap.get_string(cat).unwrap(), "hello world");
        assert_eq!(heap.string_length(cat).unwrap(), 11);

        let src = heap.allocate_byte_array(&[1, 2, 3, 4, 5]).unwrap();
        let dst = heap.allocate_array("[B", 5).unwrap();
        heap.array_copy(src, 1, dst, 0, 3).unwrap();
        assert_eq!(heap.get_array_element(dst, 0).unwrap(), Value::Int(2));
        assert_eq!(heap.get_array_element(dst, 1).unwrap(), Value::Int(3));
        assert_eq!(heap.get_array_element(dst, 2).unwrap(), Value::Int(4));
        assert_eq!(heap.get_array_element(dst, 3).unwrap(), Value::Int(0));
    }
    #[test]
    fn packed_int_arrays_cost_four_bytes_per_element_and_round_trip() {
        let mut heap = ManagedHeap::default();
        // The 2048 log: a 21,752,928-byte request used to fail with 5,788,744 bytes free.
        let pixels = 1_359_558;
        let array = heap.allocate_array("[I", pixels).unwrap();
        assert!(heap.allocated_bytes() < pixels as usize * 5, "int[] must not cost 16 bytes per pixel");
        heap.set_array_element(array, 7, Value::Int(0xff102030u32 as i32)).unwrap();
        assert_eq!(heap.get_array_element(array, 7).unwrap(), Value::Int(0xff102030u32 as i32));
        assert_eq!(heap.get_array_element(array, 8).unwrap(), Value::Int(0));
        assert!(heap.get_array_element(array, pixels).is_err());
        // Object arrays keep full-width slots so references stay traceable.
        let refs = heap.allocate_array("[Ljava/lang/Object;", 4).unwrap();
        let text = heap.allocate_string("x").unwrap();
        heap.set_array_element(refs, 1, Value::Object(text)).unwrap();
        assert_eq!(heap.get_array_element(refs, 1).unwrap(), Value::Object(text));
    }

    #[test]
    fn garbage_collection_prunes_stale_interned_string_entries() {
        let mut heap = ManagedHeap::new(4096);
        let first = heap.intern_string("temporary-interned-value").unwrap();
        assert!(heap.contains(first));
        assert!(heap.interned_strings.contains_key("temporary-interned-value"));

        let report = heap.collect_garbage(&[]);
        assert_eq!(report.objects_after, 0);
        assert!(!heap.contains(first));
        assert!(!heap.interned_strings.contains_key("temporary-interned-value"));

        let second = heap.intern_string("temporary-interned-value").unwrap();
        assert_ne!(first, second);
        assert!(heap.contains(second));
    }

}
