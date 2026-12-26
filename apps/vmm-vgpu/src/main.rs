//! Persistent Vulkan worker and single-request compatibility mode. The guest supplies pixels, never shader code,
//! device handles, quota settings, file descriptors or host addresses.
mod worker;
use std::io::{self, Read, Write};
use wgpu::{BufferUsages as U, *};

const PIXELS: usize = 64 * 64 * 4;
const STAGING: u64 = PIXELS as u64 + 16;

fn request(input: impl Read) -> io::Result<[u8; PIXELS]> {
    next_request(input)?.ok_or(io::ErrorKind::UnexpectedEof.into())
}

fn next_request(mut input: impl Read) -> io::Result<Option<[u8; PIXELS]>> {
    let mut op = [0; 4];
    // Distinguish an orderly close between frames from an aborted upload.
    loop {
        match input.read(&mut op[..1]) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    input.read_exact(&mut op[1..])?;
    if &op != b"CVG1" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unknown vGPU operation",
        ));
    }
    let mut frame = [0; PIXELS];
    input.read_exact(&mut frame)?;
    Ok(Some(frame))
}

struct Vulkan {
    device: Device,
    queue: Queue,
    pipeline: ComputePipeline,
    stamps: QuerySet,
    layout: BindGroupLayout,
}

struct Buffers {
    pixels: Buffer,
    timing: Buffer,
    staging: Buffer,
    bind: BindGroup,
}

impl Vulkan {
    fn new(adapter: Adapter) -> Result<Self, String> {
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
        let stamps = device.create_query_set(&QuerySetDescriptor {
            label: None,
            ty: QueryType::Timestamp,
            count: 2,
        });
        let layout = pipeline.get_bind_group_layout(0);
        Ok(Self {
            device,
            queue,
            pipeline,
            stamps,
            layout,
        })
    }

    fn buffers(&self) -> Result<Buffers, String> {
        let device = &self.device;
        device.push_error_scope(ErrorFilter::OutOfMemory);
        device.push_error_scope(ErrorFilter::Validation);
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

        let bind = device.create_bind_group(&BindGroupDescriptor {
            label: None,
            layout: &self.layout,
            entries: &[BindGroupEntry {
                binding: 0,
                resource: pixels.as_entire_binding(),
            }],
        });
        let validation = pollster::block_on(device.pop_error_scope());
        let allocation = pollster::block_on(device.pop_error_scope());
        if let Some(e) = allocation.or(validation) {
            return Err(format!("Session buffers: {e}"));
        }
        Ok(Buffers {
            pixels,
            timing,
            staging,
            bind,
        })
    }

    fn render(&self, resources: &Buffers, frame: &[u8; PIXELS]) -> Result<(Vec<u8>, u64), String> {
        let Self {
            device,
            queue,
            pipeline,
            stamps,
            ..
        } = self;
        let Buffers {
            pixels,
            timing,
            staging,
            bind,
        } = resources;
        queue.write_buffer(pixels, 0, frame);
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_compute_pass(&ComputePassDescriptor {
                label: None,
                timestamp_writes: Some(ComputePassTimestampWrites {
                    query_set: stamps,
                    beginning_of_pass_write_index: Some(0),
                    end_of_pass_write_index: Some(1),
                }),
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, bind, &[]);
            pass.dispatch_workgroups(8, 8, 1);
        }
        encoder.resolve_query_set(stamps, 0..2, timing, 0);
        encoder.copy_buffer_to_buffer(timing, 0, staging, 0, 16);
        encoder.copy_buffer_to_buffer(pixels, 0, staging, 16, PIXELS as u64);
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
        let ns = (ticks as f64 * queue.get_timestamp_period() as f64).ceil();
        if !ns.is_finite() || ns <= 0.0 || ns >= u64::MAX as f64 {
            return Err("GPU duration unavailable".into());
        }
        let output = data[16..].to_vec();
        drop(data);
        staging.unmap();
        Ok((output, ns as u64))
    }
}

fn schedule<T>(r: Result<T, libcorevm::gpu::scheduler::Error>) -> Result<T, String> {
    r.map_err(|e| format!("vGPU budget: {e:?}"))
}

fn hardware(name: &str) -> Result<Vulkan, String> {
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
    Vulkan::new(adapter)
}

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let name = args.next().ok_or("Specify exact Vulkan adapter name")?;
    if name == "--worker" {
        return worker::start(args);
    }
    let single = worker::Single::parse(args)?;
    let frame = request(io::stdin().lock()).map_err(|e| e.to_string())?;
    let gpu = hardware(&name)?;
    let buffers = gpu.buffers()?;
    let (result, ns) = single.execute(|| gpu.render(&buffers, &frame))?;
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
