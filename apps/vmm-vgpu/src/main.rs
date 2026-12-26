//! Single-session lab renderer. The guest supplies pixels, never shader code,
//! device handles, quota settings, file descriptors or host addresses.
use std::io::{self, Read, Write};
use wgpu::{BufferUsages as U, *};

const PIXELS: usize = 64 * 64 * 4;
const STAGING: u64 = PIXELS as u64 + 16;

fn request(mut input: impl Read) -> io::Result<[u8; PIXELS]> {
    let mut op = [0; 4];
    input.read_exact(&mut op)?;
    if &op != b"CVG1" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unknown vGPU operation",
        ));
    }
    let mut frame = [0; PIXELS];
    input.read_exact(&mut frame)?;
    Ok(frame)
}

fn render(adapter: Adapter, frame: &[u8; PIXELS]) -> Result<(Vec<u8>, u64), String> {
    let (device, queue) = pollster::block_on(adapter.request_device(
        &DeviceDescriptor {
            required_features: Features::TIMESTAMP_QUERY,
            ..Default::default()
        },
        None,
    ))
    .map_err(|e| e.to_string())?;
    let shader = device.create_shader_module(ShaderModuleDescriptor {
        label: Some("CoreVM invert RGB"),
        source: ShaderSource::Wgsl(include_str!("invert.wgsl").into()),
    });
    let pipeline = device.create_compute_pipeline(&ComputePipelineDescriptor {
        label: None,
        layout: None,
        module: &shader,
        entry_point: "main",
    });
    let buffer = |size, usage| {
        device.create_buffer(&BufferDescriptor {
            label: None,
            size,
            usage,
            mapped_at_creation: false,
        })
    };
    let pixels = buffer(PIXELS as u64, U::STORAGE | U::COPY_SRC | U::COPY_DST);
    let timing = buffer(16, U::QUERY_RESOLVE | U::COPY_SRC);
    let staging = buffer(STAGING, U::MAP_READ | U::COPY_DST);
    queue.write_buffer(&pixels, 0, frame);
    let bind = device.create_bind_group(&BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[BindGroupEntry {
            binding: 0,
            resource: pixels.as_entire_binding(),
        }],
    });
    let stamps = device.create_query_set(&QuerySetDescriptor {
        label: None,
        ty: QueryType::Timestamp,
        count: 2,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_compute_pass(&ComputePassDescriptor {
            label: None,
            timestamp_writes: Some(ComputePassTimestampWrites {
                query_set: &stamps,
                beginning_of_pass_write_index: Some(0),
                end_of_pass_write_index: Some(1),
            }),
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.dispatch_workgroups(8, 8, 1);
    }
    encoder.resolve_query_set(&stamps, 0..2, &timing, 0);
    encoder.copy_buffer_to_buffer(&timing, 0, &staging, 0, 16);
    encoder.copy_buffer_to_buffer(&pixels, 0, &staging, 16, PIXELS as u64);
    queue.submit([encoder.finish()]);
    let slice = staging.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    device.poll(Maintain::Wait);
    rx.recv()
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    let data = slice.get_mapped_range();
    let stamp = |i| u64::from_le_bytes(data[i..i + 8].try_into().unwrap());
    let ticks = stamp(8)
        .checked_sub(stamp(0))
        .ok_or("GPU timestamp reversed")?;
    let ns = (ticks as f64 * queue.get_timestamp_period() as f64).ceil() as u64;
    if ns == 0 {
        return Err("GPU duration unavailable".into());
    }
    Ok((data[16..].to_vec(), ns))
}

fn schedule<T>(r: Result<T, libcorevm::gpu::scheduler::Error>) -> Result<T, String> {
    r.map_err(|e| format!("vGPU budget: {e:?}"))
}

fn main() -> Result<(), String> {
    let name = std::env::args()
        .nth(1)
        .ok_or("Specify exact Vulkan adapter name")?;
    let frame = request(io::stdin().lock()).map_err(|e| e.to_string())?;
    let instance = Instance::new(InstanceDescriptor {
        backends: Backends::VULKAN,
        ..Default::default()
    });
    let mut cards = instance
        .enumerate_adapters(Backends::VULKAN)
        .into_iter()
        .filter(|a| {
            let info = a.get_info();
            info.name == name
                && matches!(
                    info.device_type,
                    DeviceType::DiscreteGpu | DeviceType::IntegratedGpu
                )
        });
    let adapter = cards.next().ok_or("Hardware adapter unavailable")?;
    if cards.next().is_some() {
        return Err("Ambiguous adapter name".into());
    }
    // One session per test process. Budget only the explicit buffer payloads.
    // On any device failure terminate the worker without accepting more jobs.
    let mut pool = schedule(libcorevm::gpu::scheduler::Scheduler::new(4 << 30))?;
    schedule(pool.register(1, 20, 4 << 30))?;
    let reservation = schedule(pool.allocate(1, STAGING + PIXELS as u64 + 16))?;
    schedule(pool.set_ready(1, true))?;
    let ticket = schedule(pool.dispatch())?.ok_or("No vGPU dispatch")?;
    let (result, ns) = render(adapter, &frame)?;
    schedule(pool.complete(ticket, ns))?;
    schedule(pool.set_ready(1, false))?;
    schedule(pool.free(1, reservation))?;
    schedule(pool.unregister(1))?;
    eprintln!("Vulkan adapter={name} gpu_ns={ns}");
    io::stdout().write_all(&result).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_fixed_operation() {
        assert!(request(&b"CVG1short"[..]).is_err());
        assert!(request(&b"CVG2"[..]).is_err());
        let data = [42; PIXELS];
        assert_eq!(request((&b"CVG1"[..]).chain(&data[..])).unwrap(), data);
    }
}
