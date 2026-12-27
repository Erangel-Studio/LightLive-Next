#[cfg(target_os = "windows")]
extern "C" {
    pub fn native_texture_encoder_create(
        d3d11_device: *mut std::ffi::c_void,
        input_width: u32,
        input_height: u32,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        callback: Option<
            unsafe extern "C" fn(
                user_data: *mut std::ffi::c_void,
                width: u32,
                height: u32,
                data: *const u8,
                size: usize,
                timestamp_us: u64,
                keyframe: bool,
            ),
        >,
        user_data: *mut std::ffi::c_void,
    ) -> *mut std::ffi::c_void;
    pub fn native_texture_encoder_submit(
        encoder: *mut std::ffi::c_void,
        texture: *mut std::ffi::c_void,
        timestamp_us: u64,
        force_keyframe: bool,
        bitrate_bps: u32,
    ) -> bool;
    pub fn native_texture_encoder_poll(encoder: *mut std::ffi::c_void) -> bool;
    pub fn native_texture_encoder_error(encoder: *mut std::ffi::c_void) -> i32;
    pub fn native_texture_encoder_nvenc_stage(encoder: *mut std::ffi::c_void) -> i32;
    pub fn native_texture_encoder_backend(encoder: *mut std::ffi::c_void) -> i32;
    pub fn native_texture_encoder_pending(encoder: *mut std::ffi::c_void) -> u32;
    pub fn native_texture_encoder_destroy(encoder: *mut std::ffi::c_void);
}
