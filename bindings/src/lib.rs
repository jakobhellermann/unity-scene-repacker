#![allow(clippy::missing_safety_doc)]
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int};
use std::io::Cursor;
use std::path::Path;

use anyhow::{Context as _, Result, bail, ensure};
use indexmap::IndexMap;
use rabex_convert::compat::SortingLayer;
use rabex_env::Environment;
use rabex_env::resolver::GameFiles;
use unity_scene_repacker::bundle_file::{BundleOptions, BundleSource, bundle_file};
use unity_scene_repacker::dependency_addressables::{CatalogBundle, Dependencies};
use unity_scene_repacker::rabex::files::bundlefile::CompressionType;
use unity_scene_repacker::rabex::objects::ClassId;
use unity_scene_repacker::rabex::tpk::TpkTypeTreeBlob;
use unity_scene_repacker::rabex::typetree::typetree_cache::sync::TypeTreeCache;
use unity_scene_repacker::rewrite_rules::RewriteRule;
use unity_scene_repacker::{RepackSettings, Stats, dependency_addressables};

#[repr(C)]
pub struct CStats {
    pub objects_before: c_int,
    pub objects_after: c_int,
}

enum Mode {
    SceneBundle = 0,
    AssetBundle = 1,
    AssetBundleShallow = 2,
}

/// A game to repack objects from.
pub struct Game {
    env: Environment,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn game_open(
    game_dir: *const c_char,
    error: *mut *const c_char,
) -> *mut Game {
    let result = (|| -> Result<Game> {
        let game_dir = unsafe { CStr::from_ptr(game_dir) }.to_str()?;
        let game_files = GameFiles::probe(Path::new(game_dir))?;
        let env = Environment::new(game_files, TypeTreeCache::new(TpkTypeTreeBlob::embedded()));
        Ok(Game { env })
    })();
    match result {
        Ok(game) => Box::into_raw(Box::new(game)),
        Err(e) => {
            unsafe { *error = error_string(e) };
            std::ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn game_free(game: *mut Game) {
    drop(unsafe { Box::from_raw(game) });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn game_info(
    game: *const Game,
    bundle_version: *mut *mut c_char,
    unity_version: *mut *mut c_char,
    error: *mut *const c_char,
) {
    let game = unsafe { &*game };
    let result = (|| -> Result<(CString, CString)> {
        let info = unity_scene_repacker::game_info::game_info(&game.env)?;
        Ok((
            CString::new(info.bundle_version)?,
            CString::new(info.unity_version)?,
        ))
    })();
    match result {
        Ok((bundle, unity)) => unsafe {
            *bundle_version = bundle.into_raw();
            *unity_version = unity.into_raw();
        },
        Err(e) => unsafe { *error = error_string(e) },
    }
}

/// Options of [`repack`]. Flags that don't apply to `mode` must be false.
#[repr(C)]
pub struct RepackOptions {
    /// 0 = scene bundle, 1 = asset bundle, 2 = shallow asset bundle
    pub mode: u8,
    /// 0 = none, 2 = lz4
    pub compression: u8,
    /// scene and asset bundle
    pub disable_roots: bool,
    /// asset bundle
    pub write_typetrees: bool,
    /// asset bundle: reference the game files the bundle depends on as `deps/<file>.bundle`
    /// (see `dependency_file_bundle`), and return an Addressables catalog for it
    pub emit_catalog: bool,
    /// asset bundle: see [`rewrite_rules`]
    pub rewrite_rules: *const c_char,
    /// asset bundle with `emit_catalog`: JSON5 array of scene names, repacked whole into the scene bundle
    /// `<name>.scenes`; null for none
    pub scenes: *const c_char,
}

/// Repacks the objects of `objects_json` (JSON5, scene name to gameobject paths) into a bundle.
///
/// With `emit_catalog`, `catalog_data` receives the catalog and `dependencies` the
/// newline-separated game files the catalog references, otherwise they are set to null.
/// `scene_bundle_data` receives the bundle of `RepackOptions::scenes`, or null without scenes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn repack(
    game: *const Game,
    name: *const c_char,
    objects_json: *const c_char,
    options: *const RepackOptions,
    error: *mut *const c_char,
    stats: *mut CStats,
    bundle_size: *mut c_int,
    bundle_data: *mut *mut u8,
    scene_bundle_size: *mut c_int,
    scene_bundle_data: *mut *mut u8,
    catalog_size: *mut c_int,
    catalog_data: *mut *mut u8,
    dependencies: *mut *const c_char,
) {
    unsafe {
        let game = &*game;
        let options = &*options;
        let result = (|| -> Result<_> {
            let name = CStr::from_ptr(name).to_str()?;
            let objects_json = CStr::from_ptr(objects_json).to_str()?;
            let rewrite_rules = rewrite_rules(options.rewrite_rules)?;
            let scenes = scenes(options.scenes)?;
            repack_inner(
                &game.env,
                name,
                objects_json,
                options,
                &rewrite_rules,
                &scenes,
            )
        })();
        *catalog_size = 0;
        *catalog_data = std::ptr::null_mut();
        *dependencies = std::ptr::null();
        write_null(scene_bundle_size, scene_bundle_data);
        match result {
            Ok(result) => {
                *stats = CStats {
                    objects_before: result.stats.objects_before as c_int,
                    objects_after: result.stats.objects_after as c_int,
                };
                write_array(result.bundle, bundle_size, bundle_data);
                if let Some(scene_bundle) = result.scene_bundle {
                    write_array(scene_bundle, scene_bundle_size, scene_bundle_data);
                }
                if let Some((catalog, files)) = result.catalog {
                    write_array(catalog, catalog_size, catalog_data);
                    *dependencies = CString::new(files.join("\n"))
                        .expect("game file paths contain no nul bytes")
                        .into_raw();
                }
            }
            Err(e) => {
                *error = error_string(e);
                write_null(bundle_size, bundle_data);
            }
        }
    }
}

struct RepackResult {
    stats: Stats,
    bundle: Vec<u8>,
    scene_bundle: Option<Vec<u8>>,
    /// The catalog and the game files it references
    catalog: Option<(Vec<u8>, Vec<String>)>,
}

fn repack_inner(
    env: &Environment,
    name: &str,
    objects_json: &str,
    options: &RepackOptions,
    rewrite_rules: &[RewriteRule],
    scenes: &[String],
) -> Result<RepackResult> {
    let mode = match options.mode {
        0 => Mode::SceneBundle,
        1 => Mode::AssetBundle,
        2 => Mode::AssetBundleShallow,
        mode => bail!("Expected 0=SceneBundle, 1=AssetBundle or 2=AssetBundleShallow, got {mode}"),
    };
    let compression = compression_type(options.compression)?;
    ensure!(
        options.emit_catalog || scenes.is_empty(),
        "scenes are only supported with emit_catalog"
    );
    if !matches!(mode, Mode::AssetBundle) {
        ensure!(
            !options.write_typetrees,
            "write_typetrees is only supported for asset bundles"
        );
        ensure!(
            !options.emit_catalog,
            "emit_catalog is only supported for asset bundles"
        );
        ensure!(
            rewrite_rules.is_empty(),
            "rewrite_rules are only supported for asset bundles"
        );
    }
    if matches!(mode, Mode::AssetBundleShallow) {
        ensure!(
            !options.disable_roots,
            "disable_roots is not supported for shallow asset bundles"
        );
    }

    let scene_objects: IndexMap<String, Vec<String>> =
        json5::from_str(objects_json).context("error parsing the objects json")?;
    let repack_settings = RepackSettings {
        scene_objects,
        extra_objects: IndexMap::new(),
        strict: true,
    };

    let mut bundle = Cursor::new(Vec::new());
    let tpk_blob = TpkTypeTreeBlob::embedded();

    if let Mode::AssetBundleShallow = mode {
        let stats = unity_scene_repacker::pack_to_shallow_asset_bundle(
            env,
            &mut bundle,
            name,
            repack_settings,
            compression,
        )?;
        return Ok(RepackResult {
            stats,
            bundle: bundle.into_inner(),
            scene_bundle: None,
            catalog: None,
        });
    }

    let is_asset_bundle = matches!(mode, Mode::AssetBundle);
    let (mut repack_scenes, extra_objects) = unity_scene_repacker::repack_scenes(
        env,
        repack_settings,
        is_asset_bundle,
        options.disable_roots,
    )?;

    if !is_asset_bundle {
        let stats = unity_scene_repacker::pack_to_scene_bundle(
            env,
            &mut bundle,
            name,
            &tpk_blob,
            repack_scenes.as_mut_slice(),
            compression,
            false,
            None,
            &[],
        )?;
        return Ok(RepackResult {
            stats,
            bundle: bundle.into_inner(),
            scene_bundle: None,
            catalog: None,
        });
    }

    let mut whole_scenes = scenes
        .iter()
        .map(|scene| unity_scene_repacker::repack_whole_scene(env, scene))
        .collect::<Result<Vec<_>>>()?;
    let dependencies = options
        .emit_catalog
        .then(|| Dependencies::new(env, &repack_scenes, &whole_scenes))
        .transpose()?;
    let mut stats = unity_scene_repacker::pack_to_asset_bundle(
        env,
        &mut bundle,
        name,
        &tpk_blob,
        repack_scenes,
        extra_objects,
        compression,
        options.write_typetrees || options.emit_catalog,
        dependencies.as_ref(),
        rewrite_rules,
    )?;

    let scene_bundle_name = format!("{name}.scenes");
    let scene_bundle = match whole_scenes.is_empty() {
        true => None,
        false => {
            let mut out = Cursor::new(Vec::new());
            let scene_stats = unity_scene_repacker::pack_to_scene_bundle(
                env,
                &mut out,
                &scene_bundle_name,
                &tpk_blob,
                &mut whole_scenes,
                compression,
                true,
                dependencies.as_ref(),
                rewrite_rules,
            )?;
            stats.objects_before += scene_stats.objects_before;
            stats.objects_after += scene_stats.objects_after;
            Some(out.into_inner())
        }
    };

    let catalog = dependencies
        .map(|dependencies| -> Result<_> {
            let asset_file = format!("{name}.bundle");
            let scene_file = format!("{scene_bundle_name}.bundle");
            let catalog = dependencies.catalog(
                env,
                name,
                Some(CatalogBundle {
                    file: &asset_file,
                    name,
                }),
                scene_bundle.is_some().then_some(CatalogBundle {
                    file: &scene_file,
                    name: &scene_bundle_name,
                }),
            )?;
            let files = dependencies
                .files()
                .into_iter()
                .map(str::to_owned)
                .collect();
            Ok((catalog.to_binary()?, files))
        })
        .transpose()?;

    Ok(RepackResult {
        stats,
        bundle: bundle.into_inner(),
        scene_bundle,
        catalog,
    })
}

/// Builds the bundle `deps/<file>.bundle` referenced by repacked bundles and catalogs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dependency_file_bundle(
    game: *const Game,
    file: *const c_char,
    compression: u8,
    rewrite_rules: *const c_char,
    error: *mut *const c_char,
    bundle_size: *mut c_int,
    bundle_data: *mut *mut u8,
) {
    unsafe {
        let game = &*game;
        let result = (|| -> Result<_> {
            let file = CStr::from_ptr(file).to_str()?;
            let compression = compression_type(compression)?;
            let rewrite_rules = self::rewrite_rules(rewrite_rules)?;
            dependency_addressables::bundle_game_file(&game.env, file, compression, &rewrite_rules)
                .with_context(|| format!("bundling {file}"))
        })();
        match result {
            Ok(bundle) => write_array(bundle, bundle_size, bundle_data),
            Err(e) => {
                *error = error_string(e);
                write_null(bundle_size, bundle_data);
            }
        }
    }
}

/// Options of [`build_bundle`].
#[repr(C)]
pub struct CBuildBundleOptions {
    /// 0 = serialized file of the player build, 1 = addressables bundle relative to the
    /// addressables build folder
    pub source_kind: u8,
    /// 0 = none, 2 = lz4
    pub compression: u8,
    /// list the assets from the ResourceManager in the container, by their `Resources.Load` path
    pub list_resources: bool,
    /// see [`rewrite_rules`]
    pub rewrite_rules: *const c_char,
    /// newline-separated class names, e.g. `MonoScript`, whose objects the file references in
    /// other files get copied in; null for none
    pub inline_external: *const c_char,
    /// the engine version the bundle declares, null for the game's
    pub target_version: *const c_char,
}

/// Bundles the serialized file or addressables bundle `source` on its own (see `bundle_file`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn build_bundle(
    game: *const Game,
    source: *const c_char,
    options: *const CBuildBundleOptions,
    error: *mut *const c_char,
    bundle_size: *mut c_int,
    bundle_data: *mut *mut u8,
) {
    unsafe {
        let game = &*game;
        let options = &*options;
        let result = (|| -> Result<_> {
            let source = CStr::from_ptr(source).to_str()?;
            let source = match options.source_kind {
                0 => BundleSource::SerializedFile(source),
                1 => BundleSource::AddressablesBundle(source),
                kind => bail!(
                    "Expected source kind 0=serialized file or 1=addressables bundle, got {kind}"
                ),
            };

            let rewrite_rules = rewrite_rules(options.rewrite_rules)?;
            let inline_external = match options.inline_external.is_null() {
                true => Vec::new(),
                false => CStr::from_ptr(options.inline_external)
                    .to_str()?
                    .lines()
                    .map(|class| class.parse::<ClassId>())
                    .collect::<Result<_, _>>()?,
            };
            let target_version = match options.target_version.is_null() {
                true => None,
                false => Some(CStr::from_ptr(options.target_version).to_str()?.parse()?),
            };

            let bundle_options = BundleOptions {
                rewrite_rules: &rewrite_rules,
                list_resources: options.list_resources,
                inline_external: &inline_external,
                target_version,
                ..Default::default()
            };

            let compression = compression_type(options.compression)?;
            let mut out = Cursor::new(Vec::new());
            bundle_file(&game.env, source, &bundle_options)?.write(&mut out, compression)?;
            Ok(out.into_inner())
        })();

        match result {
            Ok(bundle) => write_array(bundle, bundle_size, bundle_data),
            Err(e) => {
                *error = error_string(e);
                write_null(bundle_size, bundle_data);
            }
        }
    }
}

unsafe fn scenes(json: *const c_char) -> Result<Vec<String>> {
    if json.is_null() {
        return Ok(Vec::new());
    }
    let json = unsafe { CStr::from_ptr(json) }.to_str()?;
    json5::from_str(json).context("error parsing the scenes")
}

/// Replaces sorting layer `from` with `id`, which is at `index` in the target game's sorting layers.
#[repr(C)]
pub struct CSortingLayerRemap {
    pub from: i32,
    pub id: i32,
    pub index: i16,
}

/// A change to a bundle's bytes that keeps their size.
#[repr(C)]
pub struct CPatch {
    /// From the start of the bundle's data, past its header and blocks info.
    pub offset: i64,
    pub size: c_int,
    pub data: *mut u8,
}

/// The game's sorting layers, as lines of `<id>\t<name>`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sorting_layers(
    game: *const Game,
    error: *mut *const c_char,
) -> *mut c_char {
    let game = unsafe { &*game };
    let result = (|| -> Result<CString> {
        let layers = game.env.tag_manager()?.m_SortingLayers;
        let lines: String = layers
            .iter()
            .map(|layer| format!("{}\t{}\n", layer.uniqueID as i32, layer.name))
            .collect();
        Ok(CString::new(lines)?)
    })();
    match result {
        Ok(lines) => lines.into_raw(),
        Err(e) => {
            unsafe { *error = error_string(e) };
            std::ptr::null_mut()
        }
    }
}

/// Patches that make the objects of the bundle at `bundle_path`, a bundle of `game`, readable
/// by Unity `target_version` (see `rabex_convert::compat`), to be freed with `free_patches`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn compat_patches(
    game: *const Game,
    bundle_path: *const c_char,
    target_version: *const c_char,
    sorting_layer_count: c_int,
    sorting_layers: *const CSortingLayerRemap,
    error: *mut *const c_char,
    patch_count: *mut c_int,
    patches: *mut *mut CPatch,
) {
    unsafe {
        let game = &*game;
        let result = (|| -> Result<_> {
            let path = CStr::from_ptr(bundle_path).to_str()?;
            let target = CStr::from_ptr(target_version).to_str()?.parse()?;
            let sorting_layers = match sorting_layer_count {
                0 => HashMap::new(),
                count => std::slice::from_raw_parts(sorting_layers, usize::try_from(count)?)
                    .iter()
                    .map(|remap| {
                        (
                            remap.from,
                            SortingLayer {
                                id: remap.id,
                                index: remap.index,
                            },
                        )
                    })
                    .collect(),
            };

            let file = std::fs::File::open(path).with_context(|| format!("opening {path}"))?;
            // the bundle is a game file, which nothing writes while the game runs
            let bundle = memmap2::Mmap::map(&file)?;

            let source = game.env.unity_version()?;
            rabex_convert::compat::bundle_patches(
                &bundle,
                source,
                &target,
                &game.env.tpk,
                &sorting_layers,
            )
            .with_context(|| format!("patching {path}"))
        })();

        match result {
            Ok(result) => {
                let out: Box<[CPatch]> = result
                    .patches
                    .into_iter()
                    .map(|patch| CPatch {
                        offset: patch.offset as i64,
                        size: patch.bytes.len() as c_int,
                        data: Box::into_raw(patch.bytes.into_boxed_slice()).cast(),
                    })
                    .collect();
                *patch_count = out.len() as c_int;
                *patches = Box::into_raw(out).cast();
            }
            Err(e) => {
                *error = error_string(e);
                *patch_count = 0;
                *patches = std::ptr::null_mut();
            }
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn free_patches(count: c_int, patches: *mut CPatch) {
    unsafe {
        let patches = Box::from_raw(std::ptr::slice_from_raw_parts_mut(patches, count as usize));
        for patch in patches {
            free_array(patch.size, patch.data);
        }
    }
}

/// JSON5 `[{ "assembly": "Assembly-CSharp", "script": "Namespace.Class", "field": "a.b", "value": 0 }]`, to rewrite fields, or
/// `"remap": { "assembly": ..., "script": ... }` instead of field and value to bind another script.
/// `{ "assembly": ..., "remap_assembly": ... }` binds every script of an assembly to another one.
unsafe fn rewrite_rules(json: *const c_char) -> Result<Vec<RewriteRule>> {
    if json.is_null() {
        return Ok(Vec::new());
    }
    let json = unsafe { CStr::from_ptr(json) }.to_str()?;
    json5::from_str(json).context("error parsing the rewrite rules")
}

/// Only the compressions rabex is built with here, using the same numbering as `CompressionType`
fn compression_type(compression: u8) -> Result<CompressionType> {
    Ok(match compression {
        0 => CompressionType::None,
        2 => CompressionType::Lz4,
        _ => bail!("Expected compression 0=None or 2=Lz4, got {compression}"),
    })
}

/// Hands `data` to the caller, to be freed with `free_array`.
unsafe fn write_array(data: Vec<u8>, size: *mut c_int, ptr: *mut *mut u8) {
    unsafe {
        *size = data.len() as c_int;
        *ptr = Box::into_raw(data.into_boxed_slice()).cast();
    }
}

unsafe fn write_null(size: *mut c_int, ptr: *mut *mut u8) {
    unsafe {
        *size = 0;
        *ptr = std::ptr::null_mut();
    }
}

fn error_string(e: anyhow::Error) -> *const c_char {
    let message = format!("{e:?}").replace('\0', "\\0");
    CString::into_raw(CString::new(message).expect("nul bytes were escaped"))
}

/// Size and modification time of `globalgamemanagers`, or `data.unity3d` if the game is packed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn game_fingerprint(
    game_dir: *const c_char,
    error: *mut *const c_char,
) -> *mut c_char {
    let result = (|| -> Result<String> {
        let game_dir = unsafe { CStr::from_ptr(game_dir) }.to_str()?;
        let data_dir = GameFiles::probe_dir(Path::new(game_dir))?;
        let packed = data_dir.join("data.unity3d");
        let file = match packed.exists() {
            true => packed,
            false => data_dir.join("globalgamemanagers"),
        };
        let metadata =
            std::fs::metadata(&file).with_context(|| format!("reading {}", file.display()))?;
        let modified = metadata.modified()?.duration_since(std::time::UNIX_EPOCH)?;
        Ok(format!("{} {}", metadata.len(), modified.as_nanos()))
    })();
    match result {
        Ok(fingerprint) => CString::new(fingerprint)
            .expect("formatted numbers contain no nul bytes")
            .into_raw(),
        Err(e) => {
            unsafe { *error = error_string(e) };
            std::ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn format_version() -> u32 {
    unity_scene_repacker::FORMAT_VERSION
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn free_str(cstr: *mut c_char) {
    unsafe { drop(CString::from_raw(cstr)) };
}

#[unsafe(no_mangle)]
pub extern "C" fn free_array(len: c_int, data: *mut u8) {
    unsafe {
        let data = std::ptr::slice_from_raw_parts_mut(data, len as usize);
        drop(Box::from_raw(data))
    };
}

const _: () = {
    const fn assert_sync<T: Sync>() {}
    assert_sync::<Game>()
};
