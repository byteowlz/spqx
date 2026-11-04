#[path = "../build_support/metal.rs"]
mod metal;

const UPSTREAM: &str = "add_custom_command(\n  OUTPUT mlx.metallib\n  COMMAND xcrun -sdk macosx metal ${KERNEL_AIR} -o\n          ${MLX_METAL_PATH}/mlx.metallib\n)\n";

#[test]
fn metallib_link_keeps_the_configured_os_target() {
    let patched = metal::patch_metallib_link_target(UPSTREAM)
        .unwrap()
        .expect("unpatched linker must be changed");
    assert!(patched.contains(
        "metal \"-mmacosx-version-min=${CMAKE_OSX_DEPLOYMENT_TARGET}\" ${KERNEL_AIR} -o"
    ));
    assert_eq!(
        patched.replace(
            " \"-mmacosx-version-min=${CMAKE_OSX_DEPLOYMENT_TARGET}\"",
            ""
        ),
        UPSTREAM
    );
}

#[test]
fn metallib_link_patch_is_idempotent() {
    let patched = metal::patch_metallib_link_target(UPSTREAM)
        .unwrap()
        .unwrap();
    assert_eq!(metal::patch_metallib_link_target(&patched).unwrap(), None);
}

#[test]
fn unknown_or_ambiguous_link_recipes_fail_closed() {
    assert!(metal::patch_metallib_link_target("COMMAND another-linker").is_err());
    assert!(metal::patch_metallib_link_target(&UPSTREAM.repeat(2)).is_err());
}
