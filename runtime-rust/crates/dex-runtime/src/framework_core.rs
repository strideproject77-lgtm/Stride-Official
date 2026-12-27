//! Core framework behaviour shared by every application: the framework class
//! hierarchy, base-class constructors, boxed primitives, `String.format` and
//! single-dimension reflective array creation.
use crate::jni::{JniEnv, JniNativeRegistry};
use crate::resource_api::format_arguments;
use crate::resource_format::format_java;
use crate::types::Value;
use std::sync::OnceLock;
use std::time::Instant;

static MONOTONIC_EPOCH: OnceLock<Instant> = OnceLock::new();

/// The superclass of a framework class that is not part of any application DEX.
/// Used to resolve inherited framework methods such as `Activity.getString`.
/// Primitive descriptor behind `Integer.TYPE`, `Void.TYPE` and the other wrapper `TYPE` fields.
pub(crate) fn primitive_type_descriptor(class: &str, field: &str) -> Option<&'static str> {
    if field != "TYPE" {
        return None;
    }
    Some(match class {
        "Ljava/lang/Integer;" => "I",
        "Ljava/lang/Long;" => "J",
        "Ljava/lang/Short;" => "S",
        "Ljava/lang/Byte;" => "B",
        "Ljava/lang/Character;" => "C",
        "Ljava/lang/Boolean;" => "Z",
        "Ljava/lang/Float;" => "F",
        "Ljava/lang/Double;" => "D",
        "Ljava/lang/Void;" => "V",
        _ => return None,
    })
}

/// The Android API level this runtime presents to guest code.
pub(crate) const REPORTED_SDK_INT: i32 = 34;

/// Read-only static fields of framework classes that are not compile-time constants.
pub(crate) fn framework_static(class: &str, field: &str) -> Option<Value> {
    match (class, field) {
        ("Landroid/os/Build$VERSION;", "SDK_INT") => Some(Value::Int(REPORTED_SDK_INT)),
        _ => None,
    }
}

pub(crate) fn framework_superclass(class: &str) -> Option<&'static str> {
    Some(match class {
        "Landroid/app/AlertDialog;" => "Landroid/app/Dialog;",
        "Landroid/app/Dialog;" => "Ljava/lang/Object;",
        "Ljava/lang/Exception;" | "Ljava/lang/Error;" => "Ljava/lang/Throwable;",
        "Ljava/lang/RuntimeException;" | "Ljava/io/IOException;" | "Ljava/lang/InterruptedException;"
        | "Ljava/lang/ReflectiveOperationException;" | "Ljava/util/concurrent/TimeoutException;"
        | "Ljava/lang/CloneNotSupportedException;" => "Ljava/lang/Exception;",
        "Ljava/lang/IllegalArgumentException;" | "Ljava/lang/IllegalStateException;"
        | "Ljava/lang/NullPointerException;" | "Ljava/lang/ClassCastException;"
        | "Ljava/lang/IndexOutOfBoundsException;" | "Ljava/lang/UnsupportedOperationException;"
        | "Ljava/lang/ArithmeticException;" | "Ljava/lang/NegativeArraySizeException;"
        | "Ljava/lang/ArrayStoreException;" | "Ljava/lang/SecurityException;"
        | "Ljava/util/ConcurrentModificationException;" | "Ljava/util/NoSuchElementException;"
        | "Landroid/content/res/Resources$NotFoundException;" => "Ljava/lang/RuntimeException;",
        "Ljava/lang/NumberFormatException;" => "Ljava/lang/IllegalArgumentException;",
        "Ljava/lang/ArrayIndexOutOfBoundsException;" | "Ljava/lang/StringIndexOutOfBoundsException;"
            => "Ljava/lang/IndexOutOfBoundsException;",
        "Ljava/io/FileNotFoundException;" => "Ljava/io/IOException;",
        "Ljava/lang/ClassNotFoundException;" | "Ljava/lang/NoSuchMethodException;"
        | "Ljava/lang/NoSuchFieldException;" | "Ljava/lang/InstantiationException;"
        | "Ljava/lang/IllegalAccessException;" => "Ljava/lang/ReflectiveOperationException;",
        "Ljava/lang/VirtualMachineError;" | "Ljava/lang/AssertionError;"
        | "Ljava/lang/LinkageError;" => "Ljava/lang/Error;",
        "Ljava/lang/ThreadLocal;" | "Ljava/util/Random;" => "Ljava/lang/Object;",
        "Ljava/util/concurrent/ThreadLocalRandom;" => "Ljava/util/Random;",
        "Ljava/util/TreeMap;" => "Ljava/util/AbstractMap;",
        "Ljava/lang/OutOfMemoryError;" | "Ljava/lang/StackOverflowError;" => "Ljava/lang/VirtualMachineError;",
        "Ljava/lang/UnsatisfiedLinkError;" | "Ljava/lang/NoClassDefFoundError;" => "Ljava/lang/LinkageError;",
        "Landroid/app/Activity;" => "Landroid/view/ContextThemeWrapper;",
        "Landroid/view/ContextThemeWrapper;" => "Landroid/content/ContextWrapper;",
        "Landroid/app/Application;" | "Landroid/app/Service;" => "Landroid/content/ContextWrapper;",
        "Landroid/content/ContextWrapper;" => "Landroid/content/Context;",
        "Landroid/app/IntentService;" => "Landroid/app/Service;",
        "Landroid/app/ListActivity;" | "Landroid/app/NativeActivity;" => "Landroid/app/Activity;",
        "Landroidx/core/app/ComponentActivity;" => "Landroid/app/Activity;",
        "Landroidx/activity/ComponentActivity;" => "Landroidx/core/app/ComponentActivity;",
        "Landroidx/fragment/app/FragmentActivity;" => "Landroidx/activity/ComponentActivity;",
        "Landroidx/appcompat/app/AppCompatActivity;" => "Landroidx/fragment/app/FragmentActivity;",
        "Landroid/view/ViewGroup;" | "Landroid/widget/TextView;" | "Landroid/widget/ImageView;"
        | "Landroid/view/SurfaceView;" | "Landroid/widget/ProgressBar;" => "Landroid/view/View;",
        "Landroid/widget/FrameLayout;" | "Landroid/widget/LinearLayout;"
        | "Landroid/widget/RelativeLayout;" => "Landroid/view/ViewGroup;",
        "Landroid/widget/ScrollView;" => "Landroid/widget/FrameLayout;",
        "Landroid/widget/Button;" | "Landroid/widget/EditText;" => "Landroid/widget/TextView;",
        "Landroid/widget/CompoundButton;" => "Landroid/widget/Button;",
        "Landroid/widget/CheckBox;" | "Landroid/widget/Switch;"
        | "Landroid/widget/RadioButton;" => "Landroid/widget/CompoundButton;",
        "Landroid/widget/ImageButton;" => "Landroid/widget/ImageView;",
        "Landroid/opengl/GLSurfaceView;" => "Landroid/view/SurfaceView;",
        "Landroid/graphics/drawable/BitmapDrawable;" | "Landroid/graphics/drawable/ColorDrawable;"
        | "Landroid/graphics/drawable/GradientDrawable;" => "Landroid/graphics/drawable/Drawable;",
        _ => return None,
    })
}

/// Direct supertypes (superclass and interfaces) of framework and Java core
/// classes, used by `check-cast`, `instance-of` and exception matching.
pub(crate) fn framework_supertypes(class: &str) -> &'static [&'static str] {
    match class {
        "Ljava/util/HashMap;" => &["Ljava/util/AbstractMap;", "Ljava/util/Map;",
            "Ljava/lang/Cloneable;", "Ljava/io/Serializable;"],
        "Ljava/util/LinkedHashMap;" => &["Ljava/util/HashMap;"],
        "Ljava/util/WeakHashMap;" => &["Ljava/util/AbstractMap;", "Ljava/util/Map;"],
        "Ljava/util/TreeMap;" => &["Ljava/util/AbstractMap;", "Ljava/util/NavigableMap;",
            "Ljava/io/Serializable;"],
        "Ljava/util/Random;" => &["Ljava/io/Serializable;"],
        "Ljava/util/concurrent/ThreadLocalRandom;" => &["Ljava/util/Random;"],
        "Ljava/util/concurrent/ConcurrentHashMap;" => &["Ljava/util/AbstractMap;",
            "Ljava/util/concurrent/ConcurrentMap;"],
        "Ljava/util/concurrent/ConcurrentMap;" | "Ljava/util/SortedMap;"
        | "Ljava/util/AbstractMap;" => &["Ljava/util/Map;"],
        "Ljava/util/NavigableMap;" => &["Ljava/util/SortedMap;"],
        "Ljava/util/ArrayList;" => &["Ljava/util/AbstractList;", "Ljava/util/List;",
            "Ljava/util/RandomAccess;", "Ljava/lang/Cloneable;", "Ljava/io/Serializable;"],
        "Ljava/util/LinkedList;" => &["Ljava/util/AbstractList;", "Ljava/util/List;", "Ljava/util/Deque;"],
        "Ljava/util/concurrent/CopyOnWriteArrayList;" => &["Ljava/util/List;"],
        "Ljava/util/AbstractList;" => &["Ljava/util/AbstractCollection;", "Ljava/util/List;"],
        "Ljava/util/HashSet;" => &["Ljava/util/AbstractSet;", "Ljava/util/Set;",
            "Ljava/lang/Cloneable;", "Ljava/io/Serializable;"],
        "Ljava/util/LinkedHashSet;" => &["Ljava/util/HashSet;"],
        "Ljava/util/TreeSet;" => &["Ljava/util/AbstractSet;", "Ljava/util/NavigableSet;"],
        "Ljava/util/NavigableSet;" => &["Ljava/util/SortedSet;"],
        "Ljava/util/SortedSet;" => &["Ljava/util/Set;"],
        "Ljava/util/concurrent/CopyOnWriteArraySet;" => &["Ljava/util/Set;"],
        "Ljava/util/AbstractSet;" => &["Ljava/util/AbstractCollection;", "Ljava/util/Set;"],
        "Ljava/util/ArrayDeque;" => &["Ljava/util/AbstractCollection;", "Ljava/util/Deque;"],
        "Ljava/util/Deque;" => &["Ljava/util/Queue;"],
        "Ljava/util/AbstractCollection;" | "Ljava/util/List;" | "Ljava/util/Set;"
        | "Ljava/util/Queue;" => &["Ljava/util/Collection;"],
        "Ljava/util/Collection;" => &["Ljava/lang/Iterable;"],
        "Ljava/lang/String;" => &["Ljava/lang/CharSequence;", "Ljava/lang/Comparable;",
            "Ljava/io/Serializable;"],
        "Ljava/lang/StringBuilder;" | "Ljava/lang/StringBuffer;" => &["Ljava/lang/CharSequence;"],
        "Ljava/lang/Byte;" | "Ljava/lang/Short;" | "Ljava/lang/Integer;" | "Ljava/lang/Long;"
        | "Ljava/lang/Float;" | "Ljava/lang/Double;" => &["Ljava/lang/Number;", "Ljava/lang/Comparable;"],
        "Ljava/lang/Boolean;" | "Ljava/lang/Character;" => &["Ljava/lang/Comparable;",
            "Ljava/io/Serializable;"],
        "Ljava/lang/Number;" => &["Ljava/io/Serializable;"],
        _ => &[],
    }
}

/// `(boxed class, primitive descriptor)` for every Java primitive wrapper.
const BOXES: [(&str, &str); 8] = [
    ("Ljava/lang/Boolean;", "Z"),
    ("Ljava/lang/Byte;", "B"),
    ("Ljava/lang/Short;", "S"),
    ("Ljava/lang/Character;", "C"),
    ("Ljava/lang/Integer;", "I"),
    ("Ljava/lang/Long;", "J"),
    ("Ljava/lang/Float;", "F"),
    ("Ljava/lang/Double;", "D"),
];

const NUMERIC_ACCESSORS: [(&str, &str); 6] = [
    ("byteValue", "B"), ("shortValue", "S"), ("intValue", "I"),
    ("longValue", "J"), ("floatValue", "F"), ("doubleValue", "D"),
];

/// Applies Java's primitive narrowing/widening conversion to a boxed value.
fn convert(value: Value, from: &str, to: &str) -> Value {
    let (integer, real) = match from {
        "J" => (value.as_long(), value.as_long() as f64),
        "F" => (value.as_float() as i64, f64::from(value.as_float())),
        "D" => (value.as_double() as i64, value.as_double()),
        _ => (i64::from(value.as_int()), f64::from(value.as_int())),
    };
    // Floating to `int` saturates at the int range before any narrowing.
    let integer = if matches!(from, "F" | "D") && !matches!(to, "J") {
        i64::from(real as i32)
    } else {
        integer
    };
    match to {
        "B" => Value::Int(i32::from(integer as i8)),
        "S" => Value::Int(i32::from(integer as i16)),
        "C" => Value::Int(i32::from(integer as u16)),
        "Z" => Value::Int(i32::from(integer != 0)),
        "J" => Value::Long(integer),
        "F" => Value::Float(real as f32),
        "D" => Value::Double(real),
        _ => Value::Int(integer as i32),
    }
}

fn receiver(args: &[Value], what: &str) -> Result<u32, String> {
    args.first().and_then(Value::as_object).filter(|id| *id != 0)
        .ok_or_else(|| format!("{what} receiver is null"))
}

/// AlertDialog/Builder: Unity's startup paths (Google Play services checks,
/// terms dialogs) construct these before the first frame. The builder keeps
/// managed state; the dialog itself never presents UI in the runtime, so
/// show/dismiss are no-ops and isShowing stays false.
/// android.os.Looper: Unity's startup Runnables prepare loopers on worker
/// threads. One cooperative guest thread exists, so a single static looper
/// slot is accurate for the managed side; loop() returns immediately (the
/// cooperative scheduler drives everything from the pump instead).
/// Managed-object ids of the two runtime Looper slots (0 = unset). Ids are
/// validated against the heap on every read, so a runtime reset heals them.
static LOOPER_SLOTS: std::sync::Mutex<[u32; 2]> = std::sync::Mutex::new([0, 0]);

fn looper_slot(env: &mut crate::jni::JniEnv<'_>, slot: usize) -> Result<Value, String> {
    let mut slots = LOOPER_SLOTS.lock().map_err(|_| "Looper slot lock poisoned".to_owned())?;
    if slots[slot] != 0 && env.heap.get(slots[slot]).is_ok() {
        return Ok(Value::Object(slots[slot]));
    }
    let instance = env.heap.allocate_instance("Landroid/os/Looper;")
        .map_err(|error| format!("Looper allocation failed: {error:?}"))?;
    slots[slot] = instance;
    Ok(Value::Object(instance))
}

fn register_looper(jni: &mut JniNativeRegistry) {
    let looper = "Landroid/os/Looper;";
    jni.register(looper, "prepare", "()V", |env, _args| {
        looper_slot(env, 1)?;
        Ok(None)
    });
    jni.register(looper, "prepareMainLooper", "()V", |env, _args| {
        looper_slot(env, 0)?;
        looper_slot(env, 1)?;
        Ok(None)
    });
    jni.register(looper, "myLooper", "()Landroid/os/Looper;", |env, _args| {
        Ok(Some(looper_slot(env, 1)?))
    });
    jni.register(looper, "getMainLooper", "()Landroid/os/Looper;", |env, _args| {
        Ok(Some(looper_slot(env, 0)?))
    });
    jni.register(looper, "loop", "()V", |_env, _args| Ok(None));
    jni.register(looper, "quit", "()V", |_env, _args| Ok(None));
    jni.register(looper, "quitSafely", "()V", |_env, _args| Ok(None));
    jni.register(looper, "isCurrentThread", "()Z", |_env, _args| Ok(Some(Value::Int(1))));
    let handler = "Landroid/os/Handler;";
    jni.register(handler, "<init>", "()V", |_env, _args| Ok(None));
    jni.register(handler, "<init>", "(Landroid/os/Looper;)V", |_env, _args| Ok(None));
    jni.register(handler, "<init>", "(Landroid/os/Looper;Landroid/os/Handler$Callback;)V", |_env, _args| Ok(None));
    jni.register(handler, "<init>", "(Landroid/os/Handler$Callback;)V", |_env, _args| Ok(None));
    jni.register(handler, "getLooper", "()Landroid/os/Looper;", |env, _args| {
        Ok(Some(looper_slot(env, 1)?))
    });
    jni.register(handler, "obtainMessage", "()Landroid/os/Message;", |env, _args| {
        let message = env.heap.allocate_instance("Landroid/os/Message;")
            .map_err(|error| format!("Message allocation failed: {error:?}"))?;
        Ok(Some(Value::Object(message)))
    });
    jni.register(handler, "sendMessage", "(Landroid/os/Message;)Z", |_env, _args| Ok(Some(Value::Int(1))));
    jni.register(handler, "dispatchMessage", "(Landroid/os/Message;)V", |_env, _args| Ok(None));
}

fn register_alert_dialog(jni: &mut JniNativeRegistry) {
    let builder = "Landroid/app/AlertDialog$Builder;";
    let dialog = "Landroid/app/AlertDialog;";
    jni.register(builder, "<init>", "(Landroid/content/Context;)V", |_env, _args| Ok(None));
    jni.register(builder, "<init>", "(Landroid/content/Context;I)V", |_env, _args| Ok(None));
    let store_and_return_receiver = [
        ("setTitle", "(Ljava/lang/CharSequence;)Landroid/app/AlertDialog$Builder;", "title"),
        ("setTitle", "(I)Landroid/app/AlertDialog$Builder;", "title"),
        ("setMessage", "(Ljava/lang/CharSequence;)Landroid/app/AlertDialog$Builder;", "message"),
        ("setCancelable", "(Z)Landroid/app/AlertDialog$Builder;", "cancelable"),
        ("setView", "(Landroid/view/View;)Landroid/app/AlertDialog$Builder;", "view"),
        ("setItems", "([Ljava/lang/CharSequence;Landroid/content/DialogInterface$OnClickListener;)Landroid/app/AlertDialog$Builder;", "items"),
        ("setOnCancelListener", "(Landroid/content/DialogInterface$OnCancelListener;)Landroid/app/AlertDialog$Builder;", "onCancel"),
    ];
    for (name, prototype, field) in store_and_return_receiver {
        jni.register(builder, name, prototype, move |env, args| {
            let instance = receiver(args, "AlertDialog.Builder setter")?;
            env.set_object_field(instance, field, args.get(1).copied().unwrap_or(Value::Null))?;
            Ok(Some(Value::Object(instance)))
        });
    }
    // Button setters keep the caption; click listeners never fire (no UI).
    for name in ["setPositiveButton", "setNegativeButton", "setNeutralButton"] {
        for prototype in [
            "(Ljava/lang/CharSequence;Landroid/content/DialogInterface$OnClickListener;)Landroid/app/AlertDialog$Builder;",
            "(ILandroid/content/DialogInterface$OnClickListener;)Landroid/app/AlertDialog$Builder;",
        ] {
            jni.register(builder, name, prototype, |env, args| {
                let instance = receiver(args, "AlertDialog.Builder button setter")?;
                env.set_object_field(instance, "button", args.get(1).copied().unwrap_or(Value::Null))?;
                Ok(Some(Value::Object(instance)))
            });
        }
    }
    jni.register(builder, "create", "()Landroid/app/AlertDialog;", |env, _args| {
        let instance = env.heap.allocate_instance("Landroid/app/AlertDialog;").map_err(|error| format!("AlertDialog allocation failed: {error:?}"))?;
        Ok(Some(Value::Object(instance)))
    });
    jni.register(builder, "show", "()Landroid/app/AlertDialog;", |env, _args| {
        let instance = env.heap.allocate_instance("Landroid/app/AlertDialog;").map_err(|error| format!("AlertDialog allocation failed: {error:?}"))?;
        Ok(Some(Value::Object(instance)))
    });
    jni.register(dialog, "show", "()V", |_env, _args| Ok(None));
    jni.register(dialog, "dismiss", "()V", |_env, _args| Ok(None));
    jni.register(dialog, "cancel", "()V", |_env, _args| Ok(None));
    jni.register(dialog, "isShowing", "()Z", |_env, _args| Ok(Some(Value::Int(0))));
    jni.register(dialog, "setCanceledOnTouchOutside", "(Z)V", |_env, _args| Ok(None));
    // The Dialog base class carries the same lifecycle surface; Unity calls
    // these on AlertDialog receivers through the superclass chain.
    let base = "Landroid/app/Dialog;";
    jni.register(base, "<init>", "(Landroid/content/Context;)V", |_env, _args| Ok(None));
    jni.register(base, "<init>", "(Landroid/content/Context;I)V", |_env, _args| Ok(None));
    jni.register(base, "setCancelable", "(Z)V", |env, args| {
        let instance = receiver(args, "Dialog.setCancelable")?;
        env.set_object_field(instance, "cancelable", args.get(1).copied().unwrap_or(Value::Int(0)))?;
        Ok(None)
    });
    jni.register(base, "setCanceledOnTouchOutside", "(Z)V", |_env, _args| Ok(None));
    jni.register(base, "setOnCancelListener", "(Landroid/content/DialogInterface$OnCancelListener;)V", |_env, _args| Ok(None));
    jni.register(base, "setOnShowListener", "(Landroid/content/DialogInterface$OnShowListener;)V", |_env, _args| Ok(None));
    jni.register(base, "setOnDismissListener", "(Landroid/content/DialogInterface$OnDismissListener;)V", |_env, _args| Ok(None));
    jni.register(base, "setOnKeyListener", "(Landroid/content/DialogInterface$OnKeyListener;)V", |_env, _args| Ok(None));
    jni.register(base, "show", "()V", |_env, _args| Ok(None));
    jni.register(base, "dismiss", "()V", |_env, _args| Ok(None));
    jni.register(base, "cancel", "()V", |_env, _args| Ok(None));
    jni.register(base, "isShowing", "()Z", |_env, _args| Ok(Some(Value::Int(0))));
    // Dialog.getWindow is intentionally NOT registered: Activity.getWindow
    // owns the unique-signature fallback slot for "()Landroid/view/Window;",
    // and the dialog never presents UI (callers guard on null).
    jni.register(base, "setContentView", "(Landroid/view/View;)V", |_env, _args| Ok(None));
}

fn register_boxes(jni: &mut JniNativeRegistry) {
    for (class, primitive) in BOXES {
        let value_of = format!("({primitive}){class}");
        if jni.find(class, "valueOf", &value_of).is_none() {
            jni.register(class, "valueOf", &value_of, move |env, args| {
                let boxed = env.heap.allocate_instance(class)
                    .map_err(|error| format!("{class} allocation failed: {error:?}"))?;
                env.set_object_field(boxed, "value", args.first().copied().unwrap_or(Value::Int(0)))?;
                Ok(Some(Value::Object(boxed)))
            });
        }
        jni.register(class, "<init>", &format!("({primitive})V"), |env, args| {
            let boxed = receiver(args, "boxed primitive constructor")?;
            env.set_object_field(boxed, "value", args.get(1).copied().unwrap_or(Value::Int(0)))?;
            Ok(None)
        });
        let accessors: &[(&str, &str)] = match primitive {
            "Z" => &[("booleanValue", "Z")],
            "C" => &[("charValue", "C")],
            _ => &NUMERIC_ACCESSORS,
        };
        for &(name, target) in accessors {
            let prototype = format!("(){target}");
            if jni.find(class, name, &prototype).is_some() {
                continue;
            }
            jni.register(class, name, &prototype, move |env, args| {
                let boxed = receiver(args, "boxed primitive")?;
                let value = env.get_object_field(boxed, "value")?;
                Ok(Some(convert(value, primitive, target)))
            });
        }
    }
}

/// Values reported by `System.getProperty` on this runtime (an ARM64 Android device).
fn system_property(key: &str) -> Option<&'static str> {
    Some(match key {
        "line.separator" => "\n",
        "file.separator" => "/",
        "path.separator" => ":",
        "os.name" => "Linux",
        "os.arch" => "aarch64",
        "java.vendor" => "The Android Project",
        "java.vm.name" => "Dalvik",
        "java.vm.version" => "2.1.0",
        "java.specification.version" => "0.9",
        "java.io.tmpdir" => "/data/local/tmp",
        "user.dir" => "/",
        "http.agent" => "Dalvik/2.1.0 (Linux; U; Android 13)",
        _ => return None,
    })
}

/// `Throwable` state lives in `detailMessage` and `cause` fields. Stack traces
/// are not captured, so `getStackTrace` returns an empty array.
fn register_throwable(jni: &mut JniNativeRegistry) {
    let throwable = "Ljava/lang/Throwable;";
    let set = |env: &mut JniEnv<'_>, args: &[Value], message: Value, cause: Value| -> Result<Option<Value>, String> {
        let object = receiver(args, "Throwable")?;
        env.set_object_field(object, "detailMessage", message)?;
        env.set_object_field(object, "cause", cause)?;
        Ok(None)
    };
    jni.register(throwable, "<init>", "()V", move |env, args| set(env, args, Value::Null, Value::Null));
    jni.register(throwable, "<init>", "(Ljava/lang/String;)V", move |env, args| {
        set(env, args, args.get(1).copied().unwrap_or(Value::Null), Value::Null)
    });
    jni.register(throwable, "<init>", "(Ljava/lang/String;Ljava/lang/Throwable;)V", move |env, args| {
        set(env, args, args.get(1).copied().unwrap_or(Value::Null), args.get(2).copied().unwrap_or(Value::Null))
    });
    // `Throwable(Throwable)` uses the cause's toString as the message; the
    // cause class name is the closest value available without calling guest code.
    jni.register(throwable, "<init>", "(Ljava/lang/Throwable;)V", move |env, args| {
        let cause = args.get(1).copied().unwrap_or(Value::Null);
        let message = match cause.as_object().filter(|id| *id != 0) {
            Some(id) => {
                let class = env.heap.get(id).map_err(|error| format!("cause lookup failed: {error:?}"))?
                    .class_descriptor().trim_start_matches('L').trim_end_matches(';').replace('/', ".");
                Value::Object(env.new_string_utf(&class)?)
            }
            None => Value::Null,
        };
        set(env, args, message, cause)
    });
    for name in ["getMessage", "getLocalizedMessage"] {
        jni.register(throwable, name, "()Ljava/lang/String;", |env, args| {
            let object = receiver(args, "Throwable")?;
            env.get_object_field(object, "detailMessage").map(Some)
        });
    }
    jni.register(throwable, "getCause", "()Ljava/lang/Throwable;", |env, args| {
        let object = receiver(args, "Throwable")?;
        env.get_object_field(object, "cause").map(Some)
    });
    jni.register(throwable, "initCause", "(Ljava/lang/Throwable;)Ljava/lang/Throwable;", |env, args| {
        let object = receiver(args, "Throwable")?;
        env.set_object_field(object, "cause", args.get(1).copied().unwrap_or(Value::Null))?;
        Ok(Some(Value::Object(object)))
    });
    jni.register(throwable, "printStackTrace", "()V", |env, args| {
        let object = receiver(args, "Throwable")?;
        let class = env.heap.get(object).map_err(|error| format!("Throwable lookup failed: {error:?}"))?
            .class_descriptor().to_owned();
        let message = env.get_object_field(object, "detailMessage")?.as_object()
            .and_then(|id| env.heap.get_string(id).ok().map(str::to_owned));
        eprintln!("{} {}", class, message.unwrap_or_default());
        Ok(None)
    });
    jni.register(throwable, "addSuppressed", "(Ljava/lang/Throwable;)V", |_env, _args| Ok(None));
    jni.register(throwable, "fillInStackTrace", "()Ljava/lang/Throwable;", |_env, args| {
        Ok(Some(args.first().copied().unwrap_or(Value::Null)))
    });
    jni.register(throwable, "getStackTrace", "()[Ljava/lang/StackTraceElement;", |env, _args| {
        env.heap.allocate_array("[Ljava/lang/StackTraceElement;", 0)
            .map(|array| Some(Value::Object(array)))
            .map_err(|error| format!("stack trace allocation failed: {error:?}"))
    });
}

/// Context services every app reaches during startup.
fn register_context_services(jni: &mut JniNativeRegistry) {
    let intent = "Landroid/content/Intent;";
    jni.register(intent, "<init>", "(Landroid/content/Context;Ljava/lang/Class;)V", |env, args| {
        let object = receiver(args, "Intent")?;
        let class = args.get(2).and_then(Value::as_object).filter(|id| *id != 0)
            .ok_or("java.lang.NullPointerException: Intent target Class")?;
        let descriptor = env.get_object_field(class, "__stride_represented_class_descriptor")?
            .as_object().ok_or("Intent target is not a Class mirror")?;
        let name = env.get_string_utf(descriptor)?.trim_start_matches('L').trim_end_matches(';').replace('/', ".");
        // The component must be a ComponentName instance, not a bare String:
        // extract_guest_intent reads mComponent.mClass/mPackage, and the plain
        // String shape silently lost the target class so splash screens
        // startActivity()ed an Intent the launcher could never dispatch.
        let package = env.package_name().ok_or("Intent(Context, Class) requires the application package identity")?.to_owned();
        let component = env.heap.allocate_instance("Landroid/content/ComponentName;")
            .map_err(|error| format!("Intent ComponentName allocation failed: {error:?}"))?;
        let class_string = env.new_string_utf(&name)?;
        let package_string = env.new_string_utf(&package)?;
        env.set_object_field(component, "mClass", Value::Object(class_string))?;
        env.set_object_field(component, "mPackage", Value::Object(package_string))?;
        env.set_object_field(object, "mComponent", Value::Object(component))?;
        env.set_object_field(object, "mFlags", Value::Int(0))?;
        Ok(None)
    });
    // One stable app ClassLoader handle per Context; class lookup itself stays in the runtime.
    jni.register("Landroid/content/Context;", "getClassLoader", "()Ljava/lang/ClassLoader;",
        |env, args| {
            let context = receiver(args, "Context")?;
            if let Some(existing) = env.get_object_field(context, "mStrideClassLoader")?.as_object()
                .filter(|id| *id != 0)
            {
                return Ok(Some(Value::Object(existing)));
            }
            let loader = env.heap.allocate_instance("Ldalvik/system/PathClassLoader;")
                .map_err(|error| format!("ClassLoader allocation failed: {error:?}"))?;
            env.set_object_field(context, "mStrideClassLoader", Value::Object(loader))?;
            Ok(Some(Value::Object(loader)))
        });
    // The content resolver is a stateless handle: no content providers are hosted.
    jni.register("Landroid/content/Context;", "getContentResolver", "()Landroid/content/ContentResolver;",
        |env, args| {
            let context = receiver(args, "Context")?;
            if let Some(existing) = env.get_object_field(context, "mStrideContentResolver")?.as_object()
                .filter(|id| *id != 0)
            {
                return Ok(Some(Value::Object(existing)));
            }
            let resolver = env.heap.allocate_instance("Landroid/content/ContentResolver;")
                .map_err(|error| format!("ContentResolver allocation failed: {error:?}"))?;
            env.set_object_field(context, "mStrideContentResolver", Value::Object(resolver))?;
            Ok(Some(Value::Object(resolver)))
        });
    // Only the application's own package exists on this runtime.
    jni.register("Landroid/content/Context;", "createPackageContext",
        "(Ljava/lang/String;I)Landroid/content/Context;", |env, args| {
        let context = receiver(args, "Context")?;
        let requested = args.get(1).and_then(Value::as_object).filter(|id| *id != 0)
            .ok_or("java.lang.NullPointerException: package name")?;
        let requested = env.get_string_utf(requested)?.to_owned();
        match env.package_name() {
            Some(own) if own == requested => Ok(Some(Value::Object(context))),
            _ => Err(format!("android.content.pm.PackageManager$NameNotFoundException: {requested}")),
        }
    });
}

fn register_system(jni: &mut JniNativeRegistry) {
    let system = "Ljava/lang/System;";
    let optional_string = |env: &mut JniEnv<'_>, text: Option<&str>| -> Result<Option<Value>, String> {
        match text {
            Some(text) => env.new_string_utf(text).map(|id| Some(Value::Object(id))),
            None => Ok(Some(Value::Null)),
        }
    };
    jni.register(system, "getProperty", "(Ljava/lang/String;)Ljava/lang/String;", move |env, args| {
        let key = args.first().and_then(Value::as_object).filter(|id| *id != 0)
            .ok_or("java.lang.NullPointerException: System.getProperty key")?;
        let key = env.get_string_utf(key)?.to_owned();
        optional_string(env, system_property(&key))
    });
    jni.register(system, "getProperty", "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;", |env, args| {
        let key = args.first().and_then(Value::as_object).filter(|id| *id != 0)
            .ok_or("java.lang.NullPointerException: System.getProperty key")?;
        let key = env.get_string_utf(key)?.to_owned();
        match system_property(&key) {
            Some(value) => env.new_string_utf(value).map(|id| Some(Value::Object(id))),
            None => Ok(Some(args.get(1).copied().unwrap_or(Value::Null))),
        }
    });
    jni.register(system, "lineSeparator", "()Ljava/lang/String;", |env, _args| {
        env.new_string_utf("\n").map(|id| Some(Value::Object(id)))
    });
    // Apps have no environment variables on Android.
    jni.register(system, "getenv", "(Ljava/lang/String;)Ljava/lang/String;", |_env, _args| {
        Ok(Some(Value::Null))
    });
    // Application resources are served through `Resources`; the class path of
    // an APK holds no loose files, so a lookup that finds nothing returns null.
    jni.register("Ljava/lang/Class;", "getResourceAsStream", "(Ljava/lang/String;)Ljava/io/InputStream;",
        |_env, _args| Ok(Some(Value::Null)));
    jni.register(system, "nanoTime", "()J", |_env, _args| {
        // Java specifies a monotonic, arbitrary-origin clock for elapsed-time
        // measurements. Wall-clock time can jump when the system clock changes.
        let elapsed = MONOTONIC_EPOCH.get_or_init(Instant::now).elapsed();
        Ok(Some(Value::Long(elapsed.as_nanos() as i64)))
    });
}

fn format_string(env: &mut JniEnv<'_>, template: Value, arguments: Value) -> Result<Option<Value>, String> {
    let template = template.as_object().filter(|id| *id != 0)
        .ok_or("String.format format argument is null")?;
    let template = env.get_string_utf(template)?.to_owned();
    let arguments = format_arguments(env, arguments)?;
    let text = format_java(&template, &arguments)?;
    env.new_string_utf(&text).map(|id| Some(Value::Object(id)))
}

fn register_thread_local(jni: &mut JniNativeRegistry) {
    const CLASS: &str = "Ljava/lang/ThreadLocal;";
    const VALUE_FIELD: &str = "__stride_thread_local_value";
    jni.register(CLASS, "<init>", "()V", |env, args| {
        let id = receiver(args, "ThreadLocal constructor")?;
        env.set_object_field(id, VALUE_FIELD, Value::Null)?;
        Ok(None)
    });
    jni.register(CLASS, "get", "()Ljava/lang/Object;", |env, args| {
        let id = receiver(args, "ThreadLocal.get")?;
        Ok(Some(env.get_object_field(id, VALUE_FIELD)?))
    });
    jni.register(CLASS, "set", "(Ljava/lang/Object;)V", |env, args| {
        let id = receiver(args, "ThreadLocal.set")?;
        env.set_object_field(id, VALUE_FIELD, args.get(1).copied().unwrap_or(Value::Null))?;
        Ok(None)
    });
    jni.register(CLASS, "remove", "()V", |env, args| {
        let id = receiver(args, "ThreadLocal.remove")?;
        env.set_object_field(id, VALUE_FIELD, Value::Null)?;
        Ok(None)
    });
}

pub(crate) fn register_framework_core(jni: &mut JniNativeRegistry) {
    // These abstract framework bases have no constructor-visible state.
    for class in [
        "Landroid/content/BroadcastReceiver;",
        "Landroid/content/ContentProvider;",
        "Landroid/app/Service;",
    ] {
        if jni.find(class, "<init>", "()V").is_none() {
            jni.register(class, "<init>", "()V", |_env, args| {
                receiver(args, "framework constructor")?;
                Ok(None)
            });
        }
    }
    register_boxes(jni);
    register_system(jni);
    register_thread_local(jni);
    register_throwable(jni);
    crate::java_lang::register_java_lang(jni);
    register_context_services(jni);
    register_alert_dialog(jni);
    register_looper(jni);
    let string = "Ljava/lang/String;";
    jni.register(string, "format", "(Ljava/lang/String;[Ljava/lang/Object;)Ljava/lang/String;", |env, args| {
        format_string(env, args.first().copied().unwrap_or(Value::Null),
            args.get(1).copied().unwrap_or(Value::Null))
    });
    // Formatting always uses '.' decimal separators; the Locale is not applied.
    jni.register(string, "format",
        "(Ljava/util/Locale;Ljava/lang/String;[Ljava/lang/Object;)Ljava/lang/String;", |env, args| {
        format_string(env, args.get(1).copied().unwrap_or(Value::Null),
            args.get(2).copied().unwrap_or(Value::Null))
    });
    jni.register("Ljava/lang/reflect/Array;", "newInstance", "(Ljava/lang/Class;I)Ljava/lang/Object;", |env, args| {
        let class = args.first().and_then(Value::as_object).filter(|id| *id != 0)
            .ok_or("Array.newInstance component Class is null")?;
        let descriptor = env.get_object_field(class, "__stride_represented_class_descriptor")?
            .as_object().ok_or("Array.newInstance argument is not a Class mirror")?;
        let component = env.get_string_utf(descriptor)?.to_owned();
        if component == "V" {
            return Err("java.lang.IllegalArgumentException: array of void".into());
        }
        let length = args.get(1).map(Value::as_int).unwrap_or(0);
        env.heap.allocate_array(&format!("[{component}"), length)
            .map(|array| Some(Value::Object(array)))
            .map_err(|error| format!("Array.newInstance failed: {error:?}"))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap::ManagedHeap;

    fn call(jni: &JniNativeRegistry, heap: &mut ManagedHeap, class: &str, name: &str, prototype: &str,
        args: &[Value]) -> Result<Option<Value>, String> {
        let handler = jni.find(class, name, prototype)
            .unwrap_or_else(|| panic!("{class}.{name}{prototype} is not registered")).clone();
        handler(&mut JniEnv::new(heap), args)
    }

    #[test]
    fn wrapper_type_fields_name_primitive_classes() {
        assert_eq!(primitive_type_descriptor("Ljava/lang/Integer;", "TYPE"), Some("I"));
        assert_eq!(primitive_type_descriptor("Ljava/lang/Void;", "TYPE"), Some("V"));
        assert_eq!(primitive_type_descriptor("Ljava/lang/Integer;", "MAX_VALUE"), None);
        assert_eq!(primitive_type_descriptor("Lcom/app/Thing;", "TYPE"), None);
    }

    #[test]
    fn build_version_reports_the_runtime_api_level() {
        assert_eq!(framework_static("Landroid/os/Build$VERSION;", "SDK_INT"), Some(Value::Int(34)));
        assert_eq!(framework_static("Landroid/os/Build$VERSION;", "NOPE"), None);
    }

    #[test]
    fn thread_local_constructor_get_set_and_remove_are_supported() {
        let jni = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let object = heap.allocate_instance("Ljava/lang/ThreadLocal;").unwrap();
        call(&jni, &mut heap, "Ljava/lang/ThreadLocal;", "<init>", "()V", &[Value::Object(object)]).unwrap();
        assert_eq!(call(&jni, &mut heap, "Ljava/lang/ThreadLocal;", "get", "()Ljava/lang/Object;", &[Value::Object(object)]).unwrap(), Some(Value::Null));
        let value = heap.allocate_string("2048-resource-cache").unwrap();
        call(&jni, &mut heap, "Ljava/lang/ThreadLocal;", "set", "(Ljava/lang/Object;)V", &[Value::Object(object), Value::Object(value)]).unwrap();
        assert_eq!(call(&jni, &mut heap, "Ljava/lang/ThreadLocal;", "get", "()Ljava/lang/Object;", &[Value::Object(object)]).unwrap(), Some(Value::Object(value)));
        call(&jni, &mut heap, "Ljava/lang/ThreadLocal;", "remove", "()V", &[Value::Object(object)]).unwrap();
        assert_eq!(call(&jni, &mut heap, "Ljava/lang/ThreadLocal;", "get", "()Ljava/lang/Object;", &[Value::Object(object)]).unwrap(), Some(Value::Null));
    }

    #[test]
    fn boxed_values_convert_like_java_primitives() {
        let jni = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let boxed = call(&jni, &mut heap, "Ljava/lang/Double;", "valueOf", "(D)Ljava/lang/Double;",
            &[Value::Double(-300.75)]).unwrap().unwrap();
        for (name, prototype, expected) in [
            ("intValue", "()I", Value::Int(-300)),
            ("byteValue", "()B", Value::Int(-44)),
            ("longValue", "()J", Value::Long(-300)),
        ] {
            assert_eq!(call(&jni, &mut heap, "Ljava/lang/Double;", name, prototype, &[boxed]).unwrap(),
                Some(expected), "{name}");
        }
        let flag = call(&jni, &mut heap, "Ljava/lang/Boolean;", "valueOf", "(Z)Ljava/lang/Boolean;",
            &[Value::Int(1)]).unwrap().unwrap();
        assert_eq!(call(&jni, &mut heap, "Ljava/lang/Boolean;", "booleanValue", "()Z", &[flag]).unwrap(),
            Some(Value::Int(1)));
    }

    #[test]
    fn framework_collections_and_activities_are_castable_to_their_supertypes() {
        let hierarchy = crate::hierarchy::ClassHierarchy::new();
        for (target, source) in [
            ("Ljava/util/Map;", "Ljava/util/LinkedHashMap;"),
            ("Ljava/lang/Iterable;", "Ljava/util/HashSet;"),
            ("Ljava/lang/CharSequence;", "Ljava/lang/String;"),
            ("Landroid/content/Context;", "Landroid/app/Activity;"),
        ] {
            assert!(hierarchy.is_assignable_from(target, source), "{source} -> {target}");
        }
        assert!(!hierarchy.is_assignable_from("Ljava/util/List;", "Ljava/util/HashMap;"));
    }

    #[test]
    fn system_properties_report_android_values() {
        let jni = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let key = heap.allocate_string("os.arch").unwrap();
        let value = call(&jni, &mut heap, "Ljava/lang/System;", "getProperty",
            "(Ljava/lang/String;)Ljava/lang/String;", &[Value::Object(key)]).unwrap().unwrap();
        assert_eq!(heap.get_string(value.as_object().unwrap()).unwrap(), "aarch64");
        let unknown = heap.allocate_string("no.such.key").unwrap();
        assert_eq!(call(&jni, &mut heap, "Ljava/lang/System;", "getProperty",
            "(Ljava/lang/String;)Ljava/lang/String;", &[Value::Object(unknown)]).unwrap(), Some(Value::Null));
    }

    #[test]
    fn system_nano_time_is_monotonic_and_not_wall_clock_epoch_time() {
        let jni = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let first = call(&jni, &mut heap, "Ljava/lang/System;", "nanoTime", "()J", &[])
            .unwrap().unwrap().as_long();
        let second = call(&jni, &mut heap, "Ljava/lang/System;", "nanoTime", "()J", &[])
            .unwrap().unwrap().as_long();
        assert!(second >= first, "nanoTime moved backwards: {first} -> {second}");
        // A monotonic clock has an arbitrary origin; it must not expose Unix epoch time.
        assert!(second < 1_000_000_000_000_000_000_i64,
            "nanoTime unexpectedly resembles wall-clock epoch nanoseconds: {second}");
    }

    #[test]
    fn exceptions_keep_message_and_cause_through_inherited_constructors() {
        let jni = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let cause = Value::Object(heap.allocate_instance("Ljava/io/IOException;").unwrap());
        let wrapper = Value::Object(heap.allocate_instance("Ltest/AppFailure;").unwrap());
        let message = Value::Object(heap.allocate_string("disk full").unwrap());
        call(&jni, &mut heap, "Ljava/lang/Throwable;", "<init>",
            "(Ljava/lang/String;Ljava/lang/Throwable;)V", &[wrapper, message, cause]).unwrap();
        let read = call(&jni, &mut heap, "Ljava/lang/Throwable;", "getMessage", "()Ljava/lang/String;", &[wrapper])
            .unwrap().unwrap();
        assert_eq!(heap.get_string(read.as_object().unwrap()).unwrap(), "disk full");
        assert_eq!(call(&jni, &mut heap, "Ljava/lang/Throwable;", "getCause", "()Ljava/lang/Throwable;",
            &[wrapper]).unwrap(), Some(cause));
        let hierarchy = crate::hierarchy::ClassHierarchy::new();
        assert!(hierarchy.is_assignable_from("Ljava/lang/Throwable;", "Ljava/io/FileNotFoundException;"));
        assert!(hierarchy.is_assignable_from("Ljava/lang/RuntimeException;", "Ljava/lang/NumberFormatException;"));
        assert!(!hierarchy.is_assignable_from("Ljava/lang/RuntimeException;", "Ljava/io/IOException;"));
    }

    #[test]
    fn single_dimension_reflective_arrays_use_the_component_descriptor() {
        let jni = JniNativeRegistry::new();
        let mut heap = ManagedHeap::default();
        let class = heap.allocate_instance("Ljava/lang/Class;").unwrap();
        let descriptor = heap.allocate_string("Ltest/Item;").unwrap();
        heap.set_instance_field(class, "__stride_represented_class_descriptor", Value::Object(descriptor)).unwrap();
        let array = call(&jni, &mut heap, "Ljava/lang/reflect/Array;", "newInstance",
            "(Ljava/lang/Class;I)Ljava/lang/Object;", &[Value::Object(class), Value::Int(3)])
            .unwrap().unwrap().as_object().unwrap();
        assert_eq!(heap.get(array).unwrap().class_descriptor(), "[Ltest/Item;");
        assert_eq!(heap.array_length(array).unwrap(), 3);
        assert!(call(&jni, &mut heap, "Ljava/lang/reflect/Array;", "newInstance",
            "(Ljava/lang/Class;I)Ljava/lang/Object;", &[Value::Object(class), Value::Int(-1)]).is_err());
    }

    #[test]
    fn framework_chain_reaches_context_from_an_app_compat_activity() {
        let mut class = "Landroidx/appcompat/app/AppCompatActivity;";
        let mut hops = 0;
        while let Some(next) = framework_superclass(class) {
            class = next;
            hops += 1;
            assert!(hops < 16);
        }
        assert_eq!(class, "Landroid/content/Context;");
    }
}
