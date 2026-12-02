//! Oracle: the console's 2D `SW_64KB_S` addressing against D3D12's 64 KB
//! standard swizzle.
//!
//! D3D12's `D3D12_TEXTURE_LAYOUT_64KB_STANDARD_SWIZZLE` is the standard
//! 64 KiB swizzle (the pattern addrlib calls `SW_64KB_S`). The test creates
//! such a texture on WARP (or on the first hardware adapter under
//! `EMAX_TEST_ADAPTER=hw`), writes every element through `CopyTextureRegion`
//! with a marker that encodes (mip, slice, x, y), and checks that each
//! element sits at `offset(mip, x, y, slice) - offset(mip, 0, 0, slice)`
//! inside its subresource for a `Layout` built for `SW_64KB_S`.
//!
//! The test passes without checking on an adapter that reports
//! `StandardSwizzle64KBSupported = FALSE`, and says why on stdout. A refused
//! `Map` on the texture falls back to a buffer aliasing the texture's heap
//! offset, copied into a readback buffer; the path that ran is printed.
//!
//! D3D12 defines the texel layout inside each 64 KiB tile, not where a
//! resource puts packed mips. The test therefore checks only mips both sides
//! leave standard, and prints every mip it skips.
//!
//! This is a 2D oracle only. WARP's 64 KiB standard swizzle inside a volume
//! tile uses a different intra-tile interleave from addrlib's `64K_S3` row:
//! the 32x32x16 geometry matches, but the order is
//! `x0,x1,y0,y1,z0,z1,...` instead of `x0,y0,z0,y1,x1,z1,...` (observed
//! 27/11/2026), so a volume cannot be checked this way. 3D `S3` stays
//! checked against addrlib by the unit tests `layouts_match_addrlib` and
//! `deep_volumes_keep_their_chain_in_each_slabs_tail`.

#![allow(clippy::print_stdout)]

use std::ffi::c_void;
use std::mem::{self, ManuallyDrop};

use emax_core::switches::TestAdapter;
use emax_formats::{Desc, Dimension, Layout, PipeConfig, Swizzle, format};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
    D3D12_CPU_PAGE_PROPERTY_WRITE_BACK, D3D12_FEATURE_D3D12_OPTIONS,
    D3D12_FEATURE_DATA_D3D12_OPTIONS, D3D12_FENCE_FLAG_NONE, D3D12_HEAP_DESC, D3D12_HEAP_FLAG_NONE,
    D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE, D3D12_HEAP_TYPE_CUSTOM, D3D12_HEAP_TYPE_READBACK,
    D3D12_HEAP_TYPE_UPLOAD, D3D12_MEMORY_POOL_L0, D3D12_MEMORY_POOL_UNKNOWN, D3D12_PACKED_MIP_INFO,
    D3D12_PACKED_TILE, D3D12_PLACED_SUBRESOURCE_FOOTPRINT, D3D12_RANGE,
    D3D12_RESOURCE_ALIASING_BARRIER, D3D12_RESOURCE_ALLOCATION_INFO, D3D12_RESOURCE_BARRIER,
    D3D12_RESOURCE_BARRIER_0, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
    D3D12_RESOURCE_BARRIER_FLAG_NONE, D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
    D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON,
    D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE,
    D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_STATES, D3D12_RESOURCE_TRANSITION_BARRIER,
    D3D12_SUBRESOURCE_TILING, D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
    D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
    D3D12_TEXTURE_LAYOUT_64KB_STANDARD_SWIZZLE, D3D12_TEXTURE_LAYOUT_ROW_MAJOR, D3D12_TILE_SHAPE,
    D3D12CreateDevice, ID3D12CommandAllocator, ID3D12CommandList, ID3D12CommandQueue, ID3D12Device,
    ID3D12Fence, ID3D12GraphicsCommandList, ID3D12Heap, ID3D12PipelineState, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_BC1_UNORM, DXGI_FORMAT_BC7_UNORM, DXGI_FORMAT_R8_UINT,
    DXGI_FORMAT_R16_UINT, DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R32G32_UINT,
    DXGI_FORMAT_R32G32B32A32_UINT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_ADAPTER_FLAG_REMOTE, DXGI_ADAPTER_FLAG_SOFTWARE,
    DXGI_CREATE_FACTORY_FLAGS, DXGI_ERROR_NOT_FOUND, IDXGIAdapter1, IDXGIFactory6,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Interface, PCWSTR};

/// A fence that takes longer than this fails the test instead of hanging it.
const FENCE_WAIT_MS: u32 = 60_000;

/// The D3D12 tile these layouts are made of.
const TILE_BYTES: u64 = 64 * 1024;

struct Case {
    name: &'static str,
    dxgi: DXGI_FORMAT,
    width: u32,
    height: u32,
    array_size: u16,
    mips: u16,
}

const CASES: &[Case] = &[
    Case {
        name: "R8_UINT 300x200 array 3, 9 mips",
        dxgi: DXGI_FORMAT_R8_UINT,
        width: 300,
        height: 200,
        array_size: 3,
        mips: 9,
    },
    Case {
        name: "R16_UINT 300x200 array 3, 9 mips",
        dxgi: DXGI_FORMAT_R16_UINT,
        width: 300,
        height: 200,
        array_size: 3,
        mips: 9,
    },
    Case {
        name: "R32_UINT 300x200 array 3, 9 mips",
        dxgi: DXGI_FORMAT_R32_UINT,
        width: 300,
        height: 200,
        array_size: 3,
        mips: 9,
    },
    Case {
        name: "R32G32_UINT 300x200 array 3, 9 mips",
        dxgi: DXGI_FORMAT_R32G32_UINT,
        width: 300,
        height: 200,
        array_size: 3,
        mips: 9,
    },
    Case {
        name: "R32G32B32A32_UINT 300x200 array 3, 9 mips",
        dxgi: DXGI_FORMAT_R32G32B32A32_UINT,
        width: 300,
        height: 200,
        array_size: 3,
        mips: 9,
    },
    Case {
        name: "BC1_UNORM 512x512, 10 mips",
        dxgi: DXGI_FORMAT_BC1_UNORM,
        width: 512,
        height: 512,
        array_size: 1,
        mips: 10,
    },
    Case {
        name: "BC7_UNORM 512x512, 10 mips",
        dxgi: DXGI_FORMAT_BC7_UNORM,
        width: 512,
        height: 512,
        array_size: 1,
        mips: 10,
    },
];

struct CaseReport {
    checked: u64,
    checked_mips: u32,
    readback: &'static str,
    skipped: Vec<String>,
}

#[test]
fn standard_swizzle_matches_sw_64kb_s() {
    match run() {
        Ok(()) => {}
        Err(reason) => panic!("{reason}"),
    }
}

fn run() -> Result<(), String> {
    let kind = TestAdapter::from_env().map_err(|e| format!("invalid EMAX_TEST_ADAPTER: {e}"))?;
    let (device, adapter_name) = create_device(kind)?;
    if !standard_swizzle_supported(&device)? {
        println!(
            "standard_swizzle_matches_sw_64kb_s: skipped: adapter {adapter_name:?} reports \
             StandardSwizzle64KBSupported = FALSE, so it cannot run the oracle"
        );
        return Ok(());
    }
    println!(
        "standard_swizzle_matches_sw_64kb_s: adapter {adapter_name:?}, \
         StandardSwizzle64KBSupported = TRUE"
    );

    let mut total = 0u64;
    for case in CASES {
        let report = check_case(&device, case)?;
        for note in &report.skipped {
            println!("  {}: skipped {note}", case.name);
        }
        println!(
            "  {}: {} elements checked over {} {} (standard, console tail excluded); \
             readback via {}",
            case.name,
            report.checked,
            report.checked_mips,
            if report.checked_mips == 1 {
                "mip"
            } else {
                "mips"
            },
            report.readback
        );
        total += report.checked;
    }
    println!(
        "standard_swizzle_matches_sw_64kb_s: PASS on {adapter_name:?}: {total} elements \
         match SW_64KB_S addressing"
    );
    Ok(())
}

fn create_device(kind: TestAdapter) -> Result<(ID3D12Device, String), String> {
    // SAFETY: a plain flags value is passed and no pointers are involved; the
    // factory is returned with its own reference.
    let factory: IDXGIFactory6 = unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)) }
        .map_err(|e| format!("CreateDXGIFactory2: {e}"))?;
    match kind {
        TestAdapter::Warp => {
            // SAFETY: `factory` is a live IDXGIFactory6; the adapter carries its own reference.
            let adapter: IDXGIAdapter1 = unsafe { factory.EnumWarpAdapter() }
                .map_err(|e| format!("EnumWarpAdapter: {e}"))?;
            let name = adapter_name(&adapter)?;
            let device = device_on(&adapter)?;
            Ok((device, name))
        }
        TestAdapter::Hardware => {
            for index in 0.. {
                // SAFETY: `factory` is live; `index` is a plain value and an exhausted
                // enumeration reports DXGI_ERROR_NOT_FOUND.
                let adapter = match unsafe { factory.EnumAdapters1(index) } {
                    Ok(adapter) => adapter,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(e) => return Err(format!("EnumAdapters1({index}): {e}")),
                };
                if !is_hardware(&adapter)? {
                    continue;
                }
                let name = adapter_name(&adapter)?;
                if let Ok(device) = device_on(&adapter) {
                    return Ok((device, name));
                }
            }
            Err(
                "EMAX_TEST_ADAPTER=hw: no non-software adapter takes a D3D12 \
                 feature level 12_0 device"
                    .to_owned(),
            )
        }
    }
}

fn device_on(adapter: &IDXGIAdapter1) -> Result<ID3D12Device, String> {
    let mut device: Option<ID3D12Device> = None;
    // SAFETY: `adapter` is live and `device` is a valid out slot for the whole call.
    unsafe { D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_12_0, &mut device) }
        .map_err(|e| format!("D3D12CreateDevice: {e}"))?;
    device.ok_or_else(|| "D3D12CreateDevice returned no device".to_owned())
}

fn is_hardware(adapter: &IDXGIAdapter1) -> Result<bool, String> {
    // SAFETY: `adapter` is live; GetDesc1 only fills the returned struct.
    let desc =
        unsafe { adapter.GetDesc1() }.map_err(|e| format!("IDXGIAdapter1::GetDesc1: {e}"))?;
    let excluded = (DXGI_ADAPTER_FLAG_SOFTWARE.0 | DXGI_ADAPTER_FLAG_REMOTE.0) as u32;
    Ok(desc.Flags & excluded == 0)
}

fn adapter_name(adapter: &IDXGIAdapter1) -> Result<String, String> {
    // SAFETY: `adapter` is live; GetDesc1 only fills the returned struct.
    let desc =
        unsafe { adapter.GetDesc1() }.map_err(|e| format!("IDXGIAdapter1::GetDesc1: {e}"))?;
    let len = desc
        .Description
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(desc.Description.len());
    Ok(String::from_utf16_lossy(&desc.Description[..len]))
}

fn standard_swizzle_supported(device: &ID3D12Device) -> Result<bool, String> {
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
    // SAFETY: `options` is exactly the struct D3D12_FEATURE_D3D12_OPTIONS fills and the
    // size passed is its own `size_of`; the device is live.
    unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS,
            (&mut options as *mut D3D12_FEATURE_DATA_D3D12_OPTIONS).cast(),
            mem::size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS>() as u32,
        )
    }
    .map_err(|e| format!("CheckFeatureSupport(D3D12_OPTIONS): {e}"))?;
    Ok(options.StandardSwizzle64KBSupported.as_bool())
}

fn check_case(device: &ID3D12Device, case: &Case) -> Result<CaseReport, String> {
    let emax_format = format(case.dxgi.0 as u32)
        .ok_or_else(|| format!("{}: emax has no format for DXGI {}", case.name, case.dxgi.0))?;
    let mips = u32::from(case.mips);
    let array_size = u32::from(case.array_size);
    let layout = Layout::new(&Desc {
        dimension: Dimension::Tex2d,
        width: case.width,
        height: case.height,
        depth: array_size,
        mips,
        element_bytes: emax_format.bytes,
        block: emax_format.block,
        samples: 1,
        swizzle: Swizzle::SW_64KB_S,
        pipe: PipeConfig::SERIES_X,
        pipe_bank_xor: 0,
    })
    .map_err(|e| format!("{}: Layout::new(SW_64KB_S): {e}", case.name))?;
    let element_bytes = usize::try_from(emax_format.bytes)
        .map_err(|_| format!("{}: element size does not fit usize", case.name))?;

    let resource_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: u64::from(case.width),
        Height: case.height,
        DepthOrArraySize: case.array_size,
        MipLevels: case.mips,
        Format: case.dxgi,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_64KB_STANDARD_SWIZZLE,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    // SAFETY: the descriptor is a plain value and the device is live; the result is returned
    // by value.
    let allocation = unsafe { device.GetResourceAllocationInfo(0, &[resource_desc]) };
    if allocation.SizeInBytes == 0
        || allocation.SizeInBytes == u64::MAX
        || allocation.Alignment == 0
    {
        return Err(format!(
            "{}: GetResourceAllocationInfo gave size {} and alignment {} for a 64 KB standard \
             swizzle texture",
            case.name, allocation.SizeInBytes, allocation.Alignment
        ));
    }

    let heap = create_custom_heap(device, &allocation)?;
    let texture = create_placed_texture(device, &heap, &resource_desc)?;
    let subresources = mips * array_size;
    let (upload, footprints) = staged_upload(
        device,
        &layout,
        case,
        &resource_desc,
        subresources,
        element_bytes,
    )?;
    let context = CommandContext::new(device)?;
    record_upload(&context, &texture, &upload, &footprints)?;

    let (packed, tilings) = resource_tiling(device, &texture, subresources)?;
    let standard = u32::from(packed.NumStandardMips).min(mips);
    if standard == 0 {
        return Err(format!(
            "{}: GetResourceTiling reports no standard mips (NumStandardMips = {}), so the \
             swizzle cannot be checked",
            case.name, packed.NumStandardMips
        ));
    }
    let mut skipped = Vec::new();
    let mut checked = 0u64;
    let checked_mips = standard.min(layout.first_tail_mip);
    let mut readback = "Map on the texture";
    let mut map_error = None;

    'mapped: for mip in 0..standard {
        if mip >= layout.first_tail_mip {
            skipped.push(format!(
                "mip {mip} (standard in D3D12 but a console tail mip)"
            ));
            continue;
        }
        for slice in 0..array_size {
            let index = subresource_index(case, mip, slice);
            let tiled = tiled_subresource(case, &tilings, index, allocation.SizeInBytes)?;
            let mut pointer: *mut c_void = std::ptr::null_mut();
            // SAFETY: `texture` is live and `pointer` is a valid out slot; with a null read
            // range the whole subresource is mapped.
            match unsafe { texture.Map(index, None, Some(&mut pointer)) } {
                Ok(()) if !pointer.is_null() => {
                    let len = usize::try_from(tiled.bytes).map_err(|_| {
                        format!("{}: subresource {index} does not fit usize", case.name)
                    })?;
                    // SAFETY: Map returned a non-null pointer to this subresource, the tiling
                    // says it is `len` bytes long, and the pointer stays valid until Unmap.
                    let mapped = unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), len) };
                    checked += check_subresource(&layout, case, mip, slice, element_bytes, mapped)?;
                    let no_writes = D3D12_RANGE { Begin: 0, End: 0 };
                    // SAFETY: the subresource was mapped above and is not used after this.
                    unsafe { texture.Unmap(index, Some(&no_writes)) };
                }
                Ok(()) => {
                    map_error = Some("Map returned a null pointer".to_owned());
                    break 'mapped;
                }
                Err(error) => {
                    map_error = Some(format!("Map(subresource {index}): {error}"));
                    break 'mapped;
                }
            }
        }
    }

    if let Some(reason) = map_error {
        println!(
            "  {}: {reason}; reading the heap through an aliasing buffer",
            case.name
        );
        checked = 0;
        readback = "aliasing buffer copied into a readback buffer";
        let bytes = read_back(&context, &texture, &heap, allocation.SizeInBytes)?;
        for mip in 0..standard {
            if mip >= layout.first_tail_mip {
                skipped.push(format!(
                    "mip {mip} (standard in D3D12 but a console tail mip)"
                ));
                continue;
            }
            for slice in 0..array_size {
                let index = subresource_index(case, mip, slice);
                let tiled = tiled_subresource(case, &tilings, index, allocation.SizeInBytes)?;
                let start = usize::try_from(tiled.start).map_err(|_| {
                    format!(
                        "{}: subresource {index} start does not fit usize",
                        case.name
                    )
                })?;
                let len = usize::try_from(tiled.bytes).map_err(|_| {
                    format!("{}: subresource {index} does not fit usize", case.name)
                })?;
                let end = start
                    .checked_add(len)
                    .ok_or_else(|| format!("{}: subresource {index} range overflows", case.name))?;
                let data = bytes.get(start..end).ok_or_else(|| {
                    format!(
                        "{}: subresource {index} runs past the {}-byte readback",
                        case.name,
                        bytes.len()
                    )
                })?;
                checked += check_subresource(&layout, case, mip, slice, element_bytes, data)?;
            }
        }
    }

    if checked == 0 {
        return Err(format!(
            "{}: no element was checked (standard mips {standard}, first console tail mip {})",
            case.name, layout.first_tail_mip
        ));
    }
    Ok(CaseReport {
        checked,
        checked_mips,
        readback,
        skipped,
    })
}

fn create_custom_heap(
    device: &ID3D12Device,
    allocation: &D3D12_RESOURCE_ALLOCATION_INFO,
) -> Result<ID3D12Heap, String> {
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: allocation.SizeInBytes,
        Properties: D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            CreationNodeMask: 1,
            VisibleNodeMask: 1,
        },
        Alignment: allocation.Alignment,
        Flags: D3D12_HEAP_FLAG_NONE,
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: `desc` outlives the call and `heap` is a valid out slot; the device is live.
    unsafe { device.CreateHeap(&desc, &mut heap) }
        .map_err(|e| format!("CreateHeap(custom, WRITE_BACK, L0): {e}"))?;
    heap.ok_or_else(|| "CreateHeap returned no heap".to_owned())
}

fn create_placed_texture(
    device: &ID3D12Device,
    heap: &ID3D12Heap,
    desc: &D3D12_RESOURCE_DESC,
) -> Result<ID3D12Resource, String> {
    let mut texture: Option<ID3D12Resource> = None;
    // SAFETY: `heap` is a live heap at least `desc`'s allocation size and the description and
    // out slot outlive the call.
    unsafe {
        device.CreatePlacedResource(
            heap,
            0,
            desc,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut texture,
        )
    }
    .map_err(|e| format!("CreatePlacedResource(64 KB standard swizzle): {e}"))?;
    texture.ok_or_else(|| "CreatePlacedResource returned no texture".to_owned())
}

fn create_placed_buffer(
    device: &ID3D12Device,
    heap: &ID3D12Heap,
    bytes: u64,
) -> Result<ID3D12Resource, String> {
    let desc = buffer_desc(bytes);
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: the heap holds at least `bytes` bytes at offset 0 and both `desc` and the out
    // slot outlive the call.
    unsafe {
        device.CreatePlacedResource(
            heap,
            0,
            &desc,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut resource,
        )
    }
    .map_err(|e| format!("CreatePlacedResource(aliasing buffer): {e}"))?;
    resource.ok_or_else(|| "CreatePlacedResource returned no aliasing buffer".to_owned())
}

fn create_committed(
    device: &ID3D12Device,
    heap_type: D3D12_HEAP_TYPE,
    desc: &D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Result<ID3D12Resource, String> {
    let properties = D3D12_HEAP_PROPERTIES {
        Type: heap_type,
        CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_UNKNOWN,
        MemoryPoolPreference: D3D12_MEMORY_POOL_UNKNOWN,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
    };
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: `properties` and `desc` outlive the call, `resource` is a valid out slot and the
    // device is live.
    unsafe {
        device.CreateCommittedResource(
            &properties,
            D3D12_HEAP_FLAG_NONE,
            desc,
            state,
            None,
            &mut resource,
        )
    }
    .map_err(|e| format!("CreateCommittedResource: {e}"))?;
    resource.ok_or_else(|| "CreateCommittedResource returned no resource".to_owned())
}

fn buffer_desc(bytes: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    }
}

fn staged_upload(
    device: &ID3D12Device,
    layout: &Layout,
    case: &Case,
    resource_desc: &D3D12_RESOURCE_DESC,
    subresources: u32,
    element_bytes: usize,
) -> Result<(ID3D12Resource, Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>), String> {
    let count = usize::try_from(subresources)
        .map_err(|_| format!("{}: too many subresources", case.name))?;
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); count];
    let mut total = 0u64;
    // SAFETY: the output slice has `count == subresources` entries and the device and
    // descriptor are live.
    unsafe {
        device.GetCopyableFootprints(
            resource_desc,
            0,
            subresources,
            0,
            Some(footprints.as_mut_ptr()),
            None,
            None,
            Some(&mut total),
        );
    }
    if total == 0 {
        return Err(format!("{}: GetCopyableFootprints gave 0 bytes", case.name));
    }
    let upload = create_committed(
        device,
        D3D12_HEAP_TYPE_UPLOAD,
        &buffer_desc(total),
        D3D12_RESOURCE_STATE_GENERIC_READ,
    )?;
    let mut mapped: *mut c_void = std::ptr::null_mut();
    // SAFETY: the upload heap's only subresource is mapped with no read range; `mapped` is a
    // valid out slot.
    unsafe { upload.Map(0, None, Some(&mut mapped)) }.map_err(|e| format!("Map(upload): {e}"))?;
    if mapped.is_null() {
        return Err(format!(
            "{}: Map(upload) returned a null pointer",
            case.name
        ));
    }
    let len = usize::try_from(total)
        .map_err(|_| format!("{}: upload buffer does not fit usize", case.name))?;
    {
        // SAFETY: Map returned a non-null pointer to `len` writable bytes of the upload buffer,
        // which stays alive and mapped until the Unmap below.
        let staging = unsafe { std::slice::from_raw_parts_mut(mapped.cast::<u8>(), len) };
        fill_staging(staging, layout, case, &footprints, element_bytes)?;
    }
    // SAFETY: the buffer was mapped above and `staging` is not used after this.
    unsafe { upload.Unmap(0, None) };
    Ok((upload, footprints))
}

fn fill_staging(
    dst: &mut [u8],
    layout: &Layout,
    case: &Case,
    footprints: &[D3D12_PLACED_SUBRESOURCE_FOOTPRINT],
    element_bytes: usize,
) -> Result<(), String> {
    for slice in 0..u32::from(case.array_size) {
        for (mip, m) in layout.mips.iter().enumerate() {
            let index = subresource_index(case, mip as u32, slice);
            let footprint = footprints
                .get(index as usize)
                .ok_or_else(|| format!("{}: no footprint for subresource {index}", case.name))?;
            let row_pitch = footprint.Footprint.RowPitch as usize;
            let start = usize::try_from(footprint.Offset).map_err(|_| {
                format!(
                    "{}: subresource {index} offset does not fit usize",
                    case.name
                )
            })?;
            for y in 0..m.height {
                for x in 0..m.width {
                    let at = start
                        .checked_add(y as usize * row_pitch)
                        .and_then(|at| at.checked_add(x as usize * element_bytes))
                        .ok_or_else(|| format!("{}: staging offset overflows", case.name))?;
                    let end = at
                        .checked_add(element_bytes)
                        .ok_or_else(|| format!("{}: staging offset overflows", case.name))?;
                    let staging_len = dst.len();
                    let cell = dst.get_mut(at..end).ok_or_else(|| {
                        format!(
                            "{}: staging area of {staging_len} bytes is too small for mip {mip}",
                            case.name
                        )
                    })?;
                    cell.copy_from_slice(&marker(mip as u32, slice, x, y)[..element_bytes]);
                }
            }
        }
    }
    Ok(())
}

fn record_upload(
    context: &CommandContext<'_>,
    texture: &ID3D12Resource,
    upload: &ID3D12Resource,
    footprints: &[D3D12_PLACED_SUBRESOURCE_FOOTPRINT],
) -> Result<(), String> {
    submit(context, 1, |list| {
        let mut barriers = [transition(
            texture,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )];
        // SAFETY: the list is recording and the barriers carry live resources.
        unsafe { list.ResourceBarrier(&barriers) };
        release_barriers(&mut barriers);
        for (index, footprint) in footprints.iter().enumerate() {
            let destination = texture_location(texture, index as u32);
            let source = buffer_location(upload, *footprint);
            // SAFETY: the list is recording, the destination is the texture's subresource
            // `index` and the source footprint came from GetCopyableFootprints for it.
            unsafe { list.CopyTextureRegion(&destination, 0, 0, 0, &source, None) };
            release_location(destination);
            release_location(source);
        }
        let mut barriers = [transition(
            texture,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_COMMON,
        )];
        // SAFETY: the list is recording and the barrier carries a live resource.
        unsafe { list.ResourceBarrier(&barriers) };
        release_barriers(&mut barriers);
    })
}

fn read_back(
    context: &CommandContext<'_>,
    texture: &ID3D12Resource,
    heap: &ID3D12Heap,
    bytes: u64,
) -> Result<Vec<u8>, String> {
    let alias = create_placed_buffer(context.device, heap, bytes)?;
    let readback = create_committed(
        context.device,
        D3D12_HEAP_TYPE_READBACK,
        &buffer_desc(bytes),
        D3D12_RESOURCE_STATE_COPY_DEST,
    )?;
    submit(context, 2, |list| {
        let mut barriers = [
            aliasing_barrier(texture, &alias),
            transition(
                &alias,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            ),
        ];
        // SAFETY: the list is recording and every barrier carries live resources.
        unsafe { list.ResourceBarrier(&barriers) };
        release_barriers(&mut barriers);
        // SAFETY: the list is recording; the alias and the readback are live `bytes`-byte
        // buffers and the destination is in COPY_DEST state.
        unsafe { list.CopyBufferRegion(&readback, 0, &alias, 0, bytes) };
    })?;
    let len = usize::try_from(bytes).map_err(|_| "readback does not fit usize".to_owned())?;
    let range = D3D12_RANGE { Begin: 0, End: len };
    let mut mapped: *mut c_void = std::ptr::null_mut();
    // SAFETY: the readback resource is live, its only subresource is mapped with the range the
    // CPU reads, and `mapped` is a valid out slot.
    unsafe { readback.Map(0, Some(&range), Some(&mut mapped)) }
        .map_err(|e| format!("Map(readback): {e}"))?;
    if mapped.is_null() {
        return Err("Map(readback) returned a null pointer".to_owned());
    }
    // SAFETY: Map returned a non-null pointer to `len` readable bytes that stay mapped until the
    // Unmap below.
    let data = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), len) }.to_vec();
    let no_writes = D3D12_RANGE { Begin: 0, End: 0 };
    // SAFETY: the resource was mapped above and `data` owns its copy.
    unsafe { readback.Unmap(0, Some(&no_writes)) };
    Ok(data)
}

fn resource_tiling(
    device: &ID3D12Device,
    texture: &ID3D12Resource,
    subresources: u32,
) -> Result<(D3D12_PACKED_MIP_INFO, Vec<D3D12_SUBRESOURCE_TILING>), String> {
    let count = usize::try_from(subresources)
        .map_err(|_| "too many subresources for GetResourceTiling".to_owned())?;
    let mut packed = D3D12_PACKED_MIP_INFO::default();
    let mut tile_shape = D3D12_TILE_SHAPE::default();
    let mut tilings = vec![D3D12_SUBRESOURCE_TILING::default(); count];
    let mut num_tilings = subresources;
    // SAFETY: `texture` is live and `tilings` has `subresources` entries; every optional out
    // pointer refers to a live local.
    unsafe {
        device.GetResourceTiling(
            texture,
            None,
            Some(&mut packed),
            Some(&mut tile_shape),
            Some(&mut num_tilings),
            0,
            tilings.as_mut_ptr(),
        );
    }
    if num_tilings > subresources {
        return Err(format!(
            "GetResourceTiling reported {num_tilings} tilings for {subresources} subresources"
        ));
    }
    tilings.truncate(num_tilings as usize);
    Ok((packed, tilings))
}

struct TiledSubresource {
    start: u64,
    bytes: u64,
}

fn tiled_subresource(
    case: &Case,
    tilings: &[D3D12_SUBRESOURCE_TILING],
    index: u32,
    allocation: u64,
) -> Result<TiledSubresource, String> {
    let tiling = tilings.get(index as usize).ok_or_else(|| {
        format!(
            "{}: GetResourceTiling returned no tiling for subresource {index}",
            case.name
        )
    })?;
    if tiling.StartTileIndexInOverallResource == D3D12_PACKED_TILE {
        return Err(format!(
            "{}: subresource {index} is packed but was expected standard",
            case.name
        ));
    }
    let start = u64::from(tiling.StartTileIndexInOverallResource) * TILE_BYTES;
    let tiles = u64::from(tiling.WidthInTiles)
        * u64::from(tiling.HeightInTiles)
        * u64::from(tiling.DepthInTiles);
    if tiles == 0 {
        return Err(format!(
            "{}: subresource {index} reports no tiles",
            case.name
        ));
    }
    let bytes = tiles * TILE_BYTES;
    let end = start
        .checked_add(bytes)
        .ok_or_else(|| format!("{}: subresource {index} range overflows", case.name))?;
    if end > allocation {
        return Err(format!(
            "{}: subresource {index} runs to {end} but the resource is {allocation} bytes",
            case.name
        ));
    }
    Ok(TiledSubresource { start, bytes })
}

/// Checks one subresource's tile contents against `SW_64KB_S`: every element
/// must sit at `offset(mip, x, y, z) - offset(mip, 0, 0, z0)` in `bytes`,
/// which starts at the subresource's first tile.
fn check_subresource(
    layout: &Layout,
    case: &Case,
    mip: u32,
    slice: u32,
    element_bytes: usize,
    bytes: &[u8],
) -> Result<u64, String> {
    let m = layout
        .mips
        .get(mip as usize)
        .ok_or_else(|| format!("{}: no mip {mip}", case.name))?;
    let base = layout
        .offset(mip, 0, 0, slice)
        .map_err(|e| format!("{}: offset(mip {mip}, 0, 0, {slice}): {e}", case.name))?;
    let mut checked = 0u64;
    for y in 0..m.height {
        for x in 0..m.width {
            let absolute = layout.offset(mip, x, y, slice).map_err(|e| {
                format!(
                    "{}: offset(mip {mip}, x {x}, y {y}, z {slice}): {e}",
                    case.name
                )
            })?;
            let expected = absolute - base;
            let at = usize::try_from(expected).map_err(|_| {
                format!(
                    "{}: mip {mip} slice {slice} ({x}, {y}) offset {expected} does not fit usize",
                    case.name
                )
            })?;
            let end = at.checked_add(element_bytes).ok_or_else(|| {
                format!(
                    "{}: mip {mip} slice {slice} ({x}, {y}) offset {expected} overflows",
                    case.name
                )
            })?;
            let cell = bytes.get(at..end).ok_or_else(|| {
                format!(
                    "{}: mip {mip} slice {slice} ({x}, {y}) expected offset {expected} is \
                     outside the {}-byte subresource",
                    case.name,
                    bytes.len()
                )
            })?;
            let element_marker = marker(mip, slice, x, y);
            if cell != &element_marker[..element_bytes] {
                let mut actual = None;
                let mut off = 0usize;
                while off + element_bytes <= bytes.len() {
                    if bytes[off..off + element_bytes] == element_marker[..element_bytes] {
                        actual = Some(off);
                        break;
                    }
                    off += element_bytes;
                }
                let position = match actual {
                    Some(offset) if element_bytes == 1 => format!(
                        "found its marker at offset {offset}; a one-byte marker may match \
                         coincidentally, so that position may not be the element"
                    ),
                    Some(offset) => format!("found its marker at offset {offset}"),
                    None => "its marker is not in the subresource".to_owned(),
                };
                return Err(format!(
                    "{}: mip {mip} slice {slice} at ({x}, {y}): expected offset {expected} \
                     (base {base}), {position}",
                    case.name,
                ));
            }
            checked += 1;
        }
    }
    Ok(checked)
}

/// A deterministic per-element marker; the element's bytes are a prefix of
/// it, so one marker works for every element size the cases use.
fn marker(mip: u32, slice: u32, x: u32, y: u32) -> [u8; 16] {
    let mut state =
        u64::from(mip) | (u64::from(slice) << 8) | (u64::from(x) << 16) | (u64::from(y) << 32);
    let mut marker = [0u8; 16];
    for chunk in marker.as_chunks_mut::<8>().0 {
        state = splitmix64(state);
        chunk.copy_from_slice(&state.to_le_bytes());
    }
    marker
}

fn splitmix64(mut state: u64) -> u64 {
    state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut mixed = state;
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    mixed ^ (mixed >> 31)
}

/// D3D12's subresource ordinal: mip within array slice, slices after.
fn subresource_index(case: &Case, mip: u32, slice: u32) -> u32 {
    mip + slice * u32::from(case.mips)
}

struct CommandContext<'a> {
    device: &'a ID3D12Device,
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    fence: ID3D12Fence,
    event: Event,
}

impl<'a> CommandContext<'a> {
    fn new(device: &'a ID3D12Device) -> Result<CommandContext<'a>, String> {
        let queue_desc = D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            ..Default::default()
        };
        // SAFETY: `queue_desc` outlives the call and the device is live.
        let queue: ID3D12CommandQueue = unsafe { device.CreateCommandQueue(&queue_desc) }
            .map_err(|e| format!("CreateCommandQueue: {e}"))?;
        // SAFETY: the device is live and the list type is a plain value.
        let allocator: ID3D12CommandAllocator =
            unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }
                .map_err(|e| format!("CreateCommandAllocator: {e}"))?;
        // SAFETY: the device is live and the fence starts at zero with no flags.
        let fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }
            .map_err(|e| format!("CreateFence: {e}"))?;
        Ok(CommandContext {
            device,
            queue,
            allocator,
            fence,
            event: Event::new()?,
        })
    }
}

struct Event(HANDLE);

impl Event {
    fn new() -> Result<Event, String> {
        // SAFETY: no security attributes and no name are passed; the returned handle is owned
        // exclusively by the new guard, which closes it exactly once in `Drop`.
        let handle = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map_err(|e| format!("CreateEventW: {e}"))?;
        Ok(Event(handle))
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid event handle owned by this guard and never closed
        // elsewhere; a failure to close leaves nothing actionable.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn submit(
    context: &CommandContext<'_>,
    fence_value: u64,
    record: impl FnOnce(&ID3D12GraphicsCommandList),
) -> Result<(), String> {
    // SAFETY: the device, allocator and list type are live and matching; no initial pipeline
    // state is passed.
    let list: ID3D12GraphicsCommandList = unsafe {
        context.device.CreateCommandList(
            0,
            D3D12_COMMAND_LIST_TYPE_DIRECT,
            &context.allocator,
            None::<&ID3D12PipelineState>,
        )
    }
    .map_err(|e| format!("CreateCommandList: {e}"))?;
    record(&list);
    // SAFETY: the list is in the recording state and its resources outlive the submission.
    unsafe { list.Close() }.map_err(|e| format!("Close: {e}"))?;
    let command_list: ID3D12CommandList = list
        .cast()
        .map_err(|e| format!("cast to ID3D12CommandList: {e}"))?;
    // SAFETY: the queue and the closed list are live; the list stays alive until the fence
    // below has been reached.
    unsafe { context.queue.ExecuteCommandLists(&[Some(command_list)]) };
    // SAFETY: the queue, fence and event are live; the event is signalled before the queue can
    // reach the fence value, so the wait cannot miss it.
    unsafe {
        context
            .fence
            .SetEventOnCompletion(fence_value, context.event.0)
    }
    .map_err(|e| format!("SetEventOnCompletion: {e}"))?;
    // SAFETY: the queue and fence are live.
    unsafe { context.queue.Signal(&context.fence, fence_value) }
        .map_err(|e| format!("Signal: {e}"))?;
    // SAFETY: `context.event.0` is a valid, initially unsignaled event handle owned by the
    // context.
    let wait = unsafe { WaitForSingleObject(context.event.0, FENCE_WAIT_MS) };
    if wait == WAIT_OBJECT_0 {
        Ok(())
    } else if wait == WAIT_TIMEOUT {
        Err(format!(
            "GPU fence {fence_value} was not reached within {FENCE_WAIT_MS} ms"
        ))
    } else {
        Err(format!("WaitForSingleObject returned {}", wait.0))
    }
}

fn texture_location(resource: &ID3D12Resource, subresource: u32) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        pResource: ManuallyDrop::new(Some(resource.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: subresource,
        },
    }
}

fn buffer_location(
    resource: &ID3D12Resource,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        pResource: ManuallyDrop::new(Some(resource.clone())),
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: footprint,
        },
    }
}

fn release_location(mut location: D3D12_TEXTURE_COPY_LOCATION) {
    // SAFETY: `texture_location` and `buffer_location` are this test's only constructors and
    // each puts exactly one owned resource reference into `pResource`. It is taken exactly once
    // here, and the location is not used afterwards.
    unsafe { drop(ManuallyDrop::take(&mut location.pResource)) };
}

fn transition(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: ManuallyDrop::new(Some(resource.clone())),
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

fn aliasing_barrier(before: &ID3D12Resource, after: &ID3D12Resource) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Aliasing: ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                pResourceBefore: ManuallyDrop::new(Some(before.clone())),
                pResourceAfter: ManuallyDrop::new(Some(after.clone())),
            }),
        },
    }
}

fn release_barriers(barriers: &mut [D3D12_RESOURCE_BARRIER]) {
    for barrier in barriers {
        // SAFETY: `transition` and `aliasing_barrier` are this test's only constructors and
        // each puts one owned resource reference per field into the union member its `Type`
        // names. Every reference is taken exactly once here, and the barrier is not used
        // afterwards.
        unsafe {
            if barrier.Type == D3D12_RESOURCE_BARRIER_TYPE_TRANSITION {
                let mut transition_barrier = ManuallyDrop::take(&mut barrier.Anonymous.Transition);
                drop(ManuallyDrop::take(&mut transition_barrier.pResource));
            } else if barrier.Type == D3D12_RESOURCE_BARRIER_TYPE_ALIASING {
                let mut aliasing = ManuallyDrop::take(&mut barrier.Anonymous.Aliasing);
                drop(ManuallyDrop::take(&mut aliasing.pResourceBefore));
                drop(ManuallyDrop::take(&mut aliasing.pResourceAfter));
            }
        }
    }
}
