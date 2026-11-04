//! Preserve the deployment target when linking MLX's precompiled Metal archive.
pub fn patch_metallib_link_target(source: &str) -> Result<Option<String>, &'static str> {
    const ORIGINAL: &str = "COMMAND xcrun -sdk macosx metal ${KERNEL_AIR} -o";
    const PATCHED: &str = "COMMAND xcrun -sdk macosx metal \"-mmacosx-version-min=${CMAKE_OSX_DEPLOYMENT_TARGET}\" ${KERNEL_AIR} -o";
    match (
        source.matches(ORIGINAL).count(),
        source.matches(PATCHED).count(),
    ) {
        (1, 0) => Ok(Some(source.replacen(ORIGINAL, PATCHED, 1))),
        (0, 1) => Ok(None),
        _ => Err("unrecognized MLX metallib link recipe; cannot preserve deployment target"),
    }
}
