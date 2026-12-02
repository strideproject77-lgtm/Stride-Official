use super::*;
use crate::heap::ManagedHeap;

struct Fixture {
    registry: JniNativeRegistry,
    heap: ManagedHeap,
}

const STRING: u32 = 0x7f01_0000;
const ARRAY: u32 = 0x7f02_0000;
const BASE_THEME: u32 = 0x7f05_0000;
const APP_THEME: u32 = 0x7f05_0001;
const OVERLAY: u32 = 0x7f05_0002;
const BUTTON_STYLE: u32 = 0x7f05_0003;
const ATTR_ACCENT: u32 = 0x7f06_0000;
const ATTR_SIZE: u32 = 0x7f06_0001;
const ATTR_ALIAS: u32 = 0x7f06_0002;
const ATTR_BUTTON: u32 = 0x7f06_0003;
const COLOR: u32 = 0x7f07_0000;

fn value(data_type: u8, data: u32) -> ResValue {
    ResValue::new(data_type, data)
}

fn fixture() -> Fixture {
    let mut catalog = ResourceCatalog::default();
    catalog.put_string(STRING, "%1$s scored %2$d");
    catalog.put_name(STRING, "com.example", "string", "score");
    catalog.put_bag(ARRAY, 0, vec![
        (0x0200_0000, ResValue::string("alpha")),
        (0x0200_0001, value(TYPE_REFERENCE, STRING)),
    ]);
    catalog.put_color(COLOR, 0xff12_3456);
    catalog.put_bag(BASE_THEME, 0, vec![
        (ATTR_ACCENT, value(TYPE_REFERENCE, COLOR)),
        (ATTR_SIZE, value(TYPE_INT_DEC, 4)),
        (ATTR_BUTTON, value(TYPE_REFERENCE, BUTTON_STYLE)),
    ]);
    catalog.put_bag(APP_THEME, BASE_THEME, vec![
        (ATTR_SIZE, value(TYPE_INT_DEC, 7)),
        (ATTR_ALIAS, value(TYPE_ATTRIBUTE, ATTR_ACCENT)),
    ]);
    catalog.put_bag(OVERLAY, 0, vec![(ATTR_SIZE, value(TYPE_INT_DEC, 99))]);
    catalog.put_bag(BUTTON_STYLE, 0, vec![(ATTR_SIZE, value(TYPE_INT_DEC, 11))]);
    catalog.set_default_theme(APP_THEME);

    let assets = SharedAssets::default();
    for (path, bytes) in [("levels/one.txt", &b"\x01\x02\xff"[..]), ("levels/two.txt", b"2"),
        ("readme", b"r"), ("res/raw/a", b"a")] {
        assets.lock().unwrap().insert(path.to_owned(), bytes.into());
    }
    let mut registry = JniNativeRegistry::new();
    register_resource_api(&mut registry, Arc::new(Mutex::new(catalog)), assets);
    Fixture { registry, heap: ManagedHeap::default() }
}

impl Fixture {
    fn call(&mut self, class: &str, name: &str, prototype: &str, args: &[Value]) -> Result<Option<Value>, String> {
        let handler = self.registry.find(class, name, prototype)
            .unwrap_or_else(|| panic!("{class}.{name}{prototype} is not registered")).clone();
        handler(&mut JniEnv::new(&mut self.heap), args)
    }

    fn object(&mut self, class: &str) -> Value {
        Value::Object(self.heap.allocate_instance(class).unwrap())
    }

    fn string(&mut self, text: &str) -> Value {
        Value::Object(self.heap.allocate_string(text).unwrap())
    }

    fn text(&self, value: Option<Value>) -> String {
        self.heap.get_string(value.unwrap().as_object().unwrap()).unwrap().to_owned()
    }

    fn ints(&mut self, values: &[u32]) -> Value {
        let array = self.heap.allocate_array("[I", values.len() as i32).unwrap();
        for (index, value) in values.iter().enumerate() {
            self.heap.set_array_element(array, index as i32, Value::Int(*value as i32)).unwrap();
        }
        Value::Object(array)
    }

    fn typed_int(&mut self, array: Value, index: i32) -> i32 {
        self.call(TYPED_ARRAY, "getInt", "(II)I", &[array, Value::Int(index), Value::Int(-1)])
            .unwrap().unwrap().as_int()
    }
}

#[test]
fn varargs_get_string_formats_boxed_values() {
    let mut f = fixture();
    let resources = f.object(RESOURCES);
    let name = f.string("Ada");
    let boxed = f.object("Ljava/lang/Integer;");
    JniEnv::new(&mut f.heap).set_object_field(boxed.as_object().unwrap(), "value", Value::Int(2048)).unwrap();
    let array = f.heap.allocate_array("[Ljava/lang/Object;", 2).unwrap();
    f.heap.set_array_element(array, 0, name).unwrap();
    f.heap.set_array_element(array, 1, boxed).unwrap();
    let result = f.call(RESOURCES, "getString", "(I[Ljava/lang/Object;)Ljava/lang/String;",
        &[resources, Value::Int(STRING as i32), Value::Object(array)]).unwrap();
    assert_eq!(f.text(result), "Ada scored 2048");
}

#[test]
fn string_arrays_and_identifier_names_resolve_real_entries() {
    let mut f = fixture();
    let resources = f.object(RESOURCES);
    let array = f.call(RESOURCES, "getStringArray", "(I)[Ljava/lang/String;",
        &[resources, Value::Int(ARRAY as i32)]).unwrap().unwrap().as_object().unwrap();
    assert_eq!(f.heap.array_length(array).unwrap(), 2);
    let first = f.heap.get_array_element(array, 0).unwrap();
    assert_eq!(f.text(Some(first)), "alpha");

    let (name, kind) = (f.string("score"), f.string("string"));
    let id = f.call(RESOURCES, "getIdentifier",
        "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)I",
        &[resources, name, kind, Value::Null]).unwrap();
    assert_eq!(id, Some(Value::Int(STRING as i32)));
    let full = f.call(RESOURCES, "getResourceName", "(I)Ljava/lang/String;",
        &[resources, Value::Int(STRING as i32)]).unwrap();
    assert_eq!(f.text(full), "com.example:string/score");
}

#[test]
fn theme_attributes_follow_parents_overlays_and_attribute_links() {
    let mut f = fixture();
    let context = f.object("Ltest/Activity;");
    let theme = f.call(CONTEXT, "getTheme", "()Landroid/content/res/Resources$Theme;", &[context])
        .unwrap().unwrap();
    let wanted = f.ints(&[ATTR_SIZE, ATTR_ALIAS, 0x7f06_0099]);
    let attributes = f.call(THEME, "obtainStyledAttributes", "([I)Landroid/content/res/TypedArray;",
        &[theme, wanted]).unwrap().unwrap();
    assert_eq!(f.typed_int(attributes, 0), 7, "child theme overrides its parent");
    let color = f.call(TYPED_ARRAY, "getColor", "(II)I", &[attributes, Value::Int(1), Value::Int(0)]).unwrap();
    assert_eq!(color, Some(Value::Int(0xff12_3456u32 as i32)), "?attr then @color");
    let source = f.call(TYPED_ARRAY, "getResourceId", "(II)I", &[attributes, Value::Int(1), Value::Int(0)]).unwrap();
    assert_eq!(source, Some(Value::Int(COLOR as i32)));
    let present = f.call(TYPED_ARRAY, "hasValue", "(I)Z", &[attributes, Value::Int(2)]).unwrap();
    assert_eq!(present, Some(Value::Int(0)));
    assert_eq!(f.typed_int(attributes, 2), -1, "missing attribute returns the default");

    // A non-forced overlay never replaces an existing value; a forced one does.
    for (force, expected) in [(0, 7), (1, 99)] {
        f.call(THEME, "applyStyle", "(IZ)V", &[theme, Value::Int(OVERLAY as i32), Value::Int(force)]).unwrap();
        let wanted = f.ints(&[ATTR_SIZE]);
        let attributes = f.call(CONTEXT, "obtainStyledAttributes", "([I)Landroid/content/res/TypedArray;",
            &[context, wanted]).unwrap().unwrap();
        assert_eq!(f.typed_int(attributes, 0), expected);
    }
}

#[test]
fn styled_attributes_honor_explicit_and_default_styles() {
    let mut f = fixture();
    let context = f.object("Ltest/Activity;");
    let wanted = f.ints(&[ATTR_SIZE]);
    let by_attribute = f.call(CONTEXT, "obtainStyledAttributes",
        "(Landroid/util/AttributeSet;[III)Landroid/content/res/TypedArray;",
        &[context, Value::Null, wanted, Value::Int(ATTR_BUTTON as i32), Value::Int(0)]).unwrap().unwrap();
    assert_eq!(f.typed_int(by_attribute, 0), 11);
    let explicit = f.call(CONTEXT, "obtainStyledAttributes", "(I[I)Landroid/content/res/TypedArray;",
        &[context, Value::Int(OVERLAY as i32), wanted]).unwrap().unwrap();
    assert_eq!(f.typed_int(explicit, 0), 99);
    f.call(TYPED_ARRAY, "recycle", "()V", &[explicit]).unwrap();
    assert!(f.call(TYPED_ARRAY, "getInt", "(II)I", &[explicit, Value::Int(0), Value::Int(0)]).is_err());
}

#[test]
fn asset_streams_read_signed_bytes_and_list_directories() {
    let mut f = fixture();
    let manager = f.object(ASSET_MANAGER);
    let path = f.string("levels/one.txt");
    let stream = f.call(ASSET_MANAGER, "open", "(Ljava/lang/String;)Ljava/io/InputStream;",
        &[manager, path]).unwrap().unwrap();
    assert_eq!(f.call(INPUT_STREAM, "read", "()I", &[stream]).unwrap(), Some(Value::Int(1)));
    let buffer = f.heap.allocate_array("[B", 8).unwrap();
    assert_eq!(f.call(INPUT_STREAM, "read", "([B)I", &[stream, Value::Object(buffer)]).unwrap(),
        Some(Value::Int(2)));
    assert_eq!(f.heap.get_array_element(buffer, 1).unwrap(), Value::Int(-1), "bytes are signed");
    assert_eq!(f.call(INPUT_STREAM, "read", "()I", &[stream]).unwrap(), Some(Value::Int(-1)));
    f.call(INPUT_STREAM, "close", "()V", &[stream]).unwrap();
    assert!(f.call(INPUT_STREAM, "read", "()I", &[stream]).is_err());

    let missing = f.string("levels/none");
    assert!(f.call(ASSET_MANAGER, "open", "(Ljava/lang/String;)Ljava/io/InputStream;", &[manager, missing]).is_err());

    for (directory, expected) in [("", vec!["levels", "readme"]), ("levels", vec!["one.txt", "two.txt"])] {
        let directory = f.string(directory);
        let list = f.call(ASSET_MANAGER, "list", "(Ljava/lang/String;)[Ljava/lang/String;",
            &[manager, directory]).unwrap().unwrap().as_object().unwrap();
        let names: Vec<String> = (0..f.heap.array_length(list).unwrap()).map(|index| {
            let item = f.heap.get_array_element(list, index as i32).unwrap();
            f.text(Some(item))
        }).collect();
        assert_eq!(names, expected);
    }
}
