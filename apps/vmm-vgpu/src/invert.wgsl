@group(0) @binding(0) var<storage, read_write> rgba: array<u32, 4096>;

@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let index = id.y * 64u + id.x;
    rgba[index] ^= 0x00ffffffu;
}
