//! Host-fed motion sensors for the NDK `ASensor*` API. There is no sensor hardware in the
//! runtime: the Swift host (CoreMotion) enables support and feeds accelerometer samples through
//! `dex-ffi`. Until the host does so, every sensor entry point reports "no sensor" exactly as
//! before. Only the accelerometer exists. Queues created with a looper callback are not driven
//! (callbacks are never invoked); poll-style use (`ALooper_pollOnce` ident + `getEvents`) works.

use std::sync::Mutex;

use crate::arm64_guest::{Arm64AbiValue, GuestMemory};
use crate::libc_extra::{err, Ret};
use crate::libc_shim::{guest_static, SharedLibcState};

pub const TYPE_ACCELEROMETER: u64 = 1;
const EVENT_SIZE: u64 = 104;
const NEG_EAGAIN: u64 = (-11i64) as u64;

#[derive(Debug, Default)]
struct Sensors {
    supported: bool,
    sample: [f32; 3],
    generation: u64,
    timestamp_ns: i64,
    queue: Option<Queue>,
}

#[derive(Debug, Clone, Copy)]
struct Queue { ident: i32, data: u64, enabled: bool, seen_generation: u64 }

static SENSORS: Mutex<Sensors> = Mutex::new(Sensors { supported: false, sample: [0.0; 3], generation: 0, timestamp_ns: 0, queue: None });

fn lock() -> std::sync::MutexGuard<'static, Sensors> { SENSORS.lock().unwrap_or_else(|p| p.into_inner()) }

/// Host call: declares whether the device has an accelerometer the guest may see.
pub fn set_supported(supported: bool) { lock().supported = supported; }

pub fn is_supported() -> bool { lock().supported }

/// Host call: new accelerometer sample in Android axes and units (m/s^2, device at rest face-up
/// reads z = +9.81).
pub fn set_accelerometer(x: f32, y: f32, z: f32, timestamp_ns: i64) {
    let mut s = lock();
    s.sample = [x, y, z];
    s.timestamp_ns = timestamp_ns;
    s.generation += 1;
}

/// Looper integration: if the guest's sensor queue has unread data, returns `(ident, data)` for
/// `ALooper_pollOnce`.
pub fn poll_ready() -> Option<(i32, u64)> {
    let s = lock();
    let q = s.queue?;
    (s.supported && q.enabled && q.ident >= 0 && s.generation > q.seen_generation).then_some((q.ident, q.data))
}

pub fn handles(name: &str) -> bool {
    matches!(name, "ASensorManager_getInstance" | "ASensorManager_getSensorList" | "ASensorManager_getDefaultSensor"
        | "ASensorManager_createEventQueue" | "ASensorManager_destroyEventQueue" | "ASensorEventQueue_enableSensor"
        | "ASensorEventQueue_disableSensor" | "ASensorEventQueue_setEventRate" | "ASensorEventQueue_getEvents"
        | "ASensorEventQueue_hasEvents" | "ASensor_getName" | "ASensor_getType" | "ASensor_getMinDelay"
        | "ASensor_getResolution" | "ASensor_getVendor")
}

pub fn call(name: &str, args: &[Arm64AbiValue], memory: &mut GuestMemory, libc: &SharedLibcState) -> Result<Ret, String> {
    let int = |i: usize| -> u64 { match args.get(i) { Some(Arm64AbiValue::Integer(v)) => *v, _ => 0 } };
    let ok = |v: u64| Ok(Ret::Int(v));
    let mut sensors = lock();
    let supported = sensors.supported;
    let static_str = |memory: &mut GuestMemory, text: &str| -> Result<u64, String> {
        let mut g = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
        guest_static(&mut g, memory, text)
    };
    // Not supported: the exact earlier behaviour (NULL / -1 / 0).
    if !supported {
        return match name {
            "ASensorManager_getInstance" | "ASensorManager_getDefaultSensor" | "ASensorManager_createEventQueue" | "ASensor_getName" | "ASensor_getVendor" => ok(0),
            "ASensorManager_getSensorList" => {
                if int(1) != 0 { memory.write_u64(int(1), 0).map_err(err("ASensor"))?; }
                ok(0)
            }
            "ASensorEventQueue_hasEvents" => ok(0),
            "ASensor_getResolution" => Ok(Ret::F32(0.0)),
            _ => ok(u64::MAX),
        };
    }
    match name {
        "ASensorManager_getInstance" => ok(static_str(memory, "stride-sensormanager")?),
        "ASensorManager_getSensorList" => {
            let sensor = static_str(memory, "stride-sensor-accelerometer")?;
            if int(1) != 0 {
                // ASensorList is `ASensorRef const*`: a one-element array in guest memory.
                let list = memory.heap_allocate(8).map_err(err("ASensor"))?;
                memory.write_u64(list, sensor).map_err(err("ASensor"))?;
                memory.write_u64(int(1), list).map_err(err("ASensor"))?;
            }
            ok(1)
        }
        "ASensorManager_getDefaultSensor" => ok(if int(1) == TYPE_ACCELEROMETER { static_str(memory, "stride-sensor-accelerometer")? } else { 0 }),
        "ASensorManager_createEventQueue" => {
            sensors.queue = Some(Queue { ident: int(2) as u32 as i32, data: int(4), enabled: false, seen_generation: sensors.generation });
            ok(static_str(memory, "stride-sensorqueue")?)
        }
        "ASensorManager_destroyEventQueue" => { sensors.queue = None; ok(0) }
        "ASensorEventQueue_enableSensor" | "ASensorEventQueue_disableSensor" => {
            let on = name == "ASensorEventQueue_enableSensor";
            match sensors.queue.as_mut() { Some(q) => { q.enabled = on; ok(0) } None => ok(u64::MAX) }
        }
        "ASensorEventQueue_setEventRate" => ok(if sensors.queue.is_some() { 0 } else { u64::MAX }),
        "ASensorEventQueue_hasEvents" => {
            let ready = sensors.queue.is_some_and(|q| q.enabled && sensors.generation > q.seen_generation);
            ok(ready as u64)
        }
        "ASensorEventQueue_getEvents" => {
            let (events, count) = (int(1), int(2));
            let Some(q) = sensors.queue else { return ok(u64::MAX) };
            if !q.enabled { return ok(u64::MAX); }
            if sensors.generation <= q.seen_generation { return ok(NEG_EAGAIN); }
            if events == 0 || count == 0 { return ok(u64::MAX); }
            // struct ASensorEvent: i32 version, sensor, type, reserved0; i64 timestamp; f32 data[16]; u32 flags; u32 reserved1[3]
            memory.write_bytes(events, &[0u8; EVENT_SIZE as usize]).map_err(err("ASensor"))?;
            memory.write_u32(events, EVENT_SIZE as u32).map_err(err("ASensor"))?;
            memory.write_u32(events + 4, 0).map_err(err("ASensor"))?;
            memory.write_u32(events + 8, TYPE_ACCELEROMETER as u32).map_err(err("ASensor"))?;
            memory.write_u64(events + 16, sensors.timestamp_ns as u64).map_err(err("ASensor"))?;
            for (i, v) in sensors.sample.iter().enumerate() { memory.write_u32(events + 24 + i as u64 * 4, v.to_bits()).map_err(err("ASensor"))?; }
            memory.write_u8(events + 24 + 12 + 0, 0).map_err(err("ASensor"))?;
            let generation = sensors.generation;
            if let Some(q) = sensors.queue.as_mut() { q.seen_generation = generation; }
            ok(1)
        }
        "ASensor_getName" => ok(static_str(memory, "Accelerometer")?),
        "ASensor_getVendor" => ok(static_str(memory, "Apple")?),
        "ASensor_getType" => ok(TYPE_ACCELEROMETER),
        "ASensor_getMinDelay" => ok(0), // 0 = on-change/unspecified in the NDK; the host chooses the rate
        "ASensor_getResolution" => Ok(Ret::F32(0.0)), // unknown: CoreMotion does not publish one
        other => Err(format!("sensors symbol {other} has no implementation")),
    }
}

#[cfg(test)]
pub static TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    fn call_i(name: &str, args: &[u64], memory: &mut GuestMemory, libc: &SharedLibcState) -> u64 {
        let a: Vec<Arm64AbiValue> = args.iter().map(|v| Arm64AbiValue::Integer(*v)).collect();
        match call(name, &a, memory, libc).unwrap() { Ret::Int(v) => v, _ => panic!() }
    }

    #[test]
    fn unsupported_until_the_host_enables_it_then_delivers_each_sample_once() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let libc = SharedLibcState::default();
        let mut memory = GuestMemory::new(0x1000, 8 << 20).unwrap();
        memory.configure_heap(1 << 20).unwrap();
        *lock() = Sensors::default();
        assert_eq!(call_i("ASensorManager_getInstance", &[], &mut memory, &libc), 0);
        assert_eq!(call_i("ASensorManager_getDefaultSensor", &[0, 1], &mut memory, &libc), 0);
        set_supported(true);
        let manager = call_i("ASensorManager_getInstance", &[], &mut memory, &libc);
        assert_ne!(manager, 0);
        assert_eq!(call_i("ASensorManager_getDefaultSensor", &[manager, 2], &mut memory, &libc), 0, "no gyroscope");
        let accel = call_i("ASensorManager_getDefaultSensor", &[manager, 1], &mut memory, &libc);
        assert_ne!(accel, 0);
        assert_eq!(call_i("ASensor_getType", &[accel], &mut memory, &libc), 1);
        let queue = call_i("ASensorManager_createEventQueue", &[manager, 0x1111, 3, 0, 0x5150], &mut memory, &libc);
        let events = memory.heap_allocate(104).unwrap();
        assert_eq!(call_i("ASensorEventQueue_getEvents", &[queue, events, 1], &mut memory, &libc), u64::MAX, "disabled queue");
        assert_eq!(call_i("ASensorEventQueue_enableSensor", &[queue, accel], &mut memory, &libc), 0);
        assert_eq!(poll_ready(), None);
        assert_eq!(call_i("ASensorEventQueue_getEvents", &[queue, events, 1], &mut memory, &libc), (-11i64) as u64);
        set_accelerometer(1.5, -2.5, 9.81, 123_456);
        assert_eq!(poll_ready(), Some((3, 0x5150)));
        assert_eq!(call_i("ASensorEventQueue_hasEvents", &[queue], &mut memory, &libc), 1);
        assert_eq!(call_i("ASensorEventQueue_getEvents", &[queue, events, 1], &mut memory, &libc), 1);
        assert_eq!(memory.read_u32(events).unwrap(), 104);
        assert_eq!(memory.read_u32(events + 8).unwrap(), 1);
        assert_eq!(memory.read_u64(events + 16).unwrap(), 123_456);
        assert_eq!(f32::from_bits(memory.read_u32(events + 24).unwrap()), 1.5);
        assert_eq!(f32::from_bits(memory.read_u32(events + 28).unwrap()), -2.5);
        assert_eq!(f32::from_bits(memory.read_u32(events + 32).unwrap()), 9.81);
        assert_eq!(poll_ready(), None, "each sample is delivered once");
        assert_eq!(call_i("ASensorEventQueue_getEvents", &[queue, events, 1], &mut memory, &libc), (-11i64) as u64);
        let list_out = memory.heap_allocate(8).unwrap();
        assert_eq!(call_i("ASensorManager_getSensorList", &[manager, list_out], &mut memory, &libc), 1);
        let list = memory.read_u64(list_out).unwrap();
        assert_eq!(memory.read_u64(list).unwrap(), accel);
        set_supported(false);
        *lock() = Sensors::default();
    }
}
