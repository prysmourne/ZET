use crate::audio::SAMPLES;
use std::{
    ffi::{CStr, c_char, c_void},
    ptr::NonNull,
};

unsafe extern "C" {
    fn zet_audio_capture_open(error: *mut c_char, size: usize) -> *mut c_void;
    fn zet_audio_capture_read(
        capture: *mut c_void,
        samples: *mut i16,
        error: *mut c_char,
        size: usize,
    ) -> i32;
    fn zet_audio_capture_close(capture: *mut c_void);
    fn zet_speaker_open(error: *mut c_char, size: usize) -> *mut c_void;
    fn zet_speaker_write(
        speaker: *mut c_void,
        samples: *const i16,
        error: *mut c_char,
        size: usize,
    ) -> i32;
    fn zet_speaker_close(speaker: *mut c_void);
}

fn reason(error: &[c_char; 512]) -> String {
    // Each failure from SystemAudio.m supplies a NUL-terminated error message.
    unsafe { CStr::from_ptr(error.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

pub struct Capture(NonNull<c_void>);
impl Capture {
    pub fn open() -> Result<Self, String> {
        let mut error = [0; 512];
        NonNull::new(unsafe { zet_audio_capture_open(error.as_mut_ptr(), error.len()) })
            .map(Self)
            .ok_or_else(|| reason(&error))
    }
    pub fn read(&mut self, samples: &mut [i16; SAMPLES]) -> Result<bool, String> {
        let mut error = [0; 512];
        match unsafe {
            zet_audio_capture_read(
                self.0.as_ptr(),
                samples.as_mut_ptr(),
                error.as_mut_ptr(),
                error.len(),
            )
        } {
            1 => Ok(true),
            0 => Ok(false),
            _ => Err(reason(&error)),
        }
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        unsafe { zet_audio_capture_close(self.0.as_ptr()) };
    }
}

pub struct Speaker(NonNull<c_void>);
impl Speaker {
    pub fn open() -> Result<Self, String> {
        let mut error = [0; 512];
        NonNull::new(unsafe { zet_speaker_open(error.as_mut_ptr(), error.len()) })
            .map(Self)
            .ok_or_else(|| reason(&error))
    }
    pub fn write(&mut self, samples: &[i16; SAMPLES]) -> Result<(), String> {
        let mut error = [0; 512];
        if unsafe {
            zet_speaker_write(
                self.0.as_ptr(),
                samples.as_ptr(),
                error.as_mut_ptr(),
                error.len(),
            )
        } == 0
        {
            return Err(reason(&error));
        }
        Ok(())
    }
}
impl Drop for Speaker {
    fn drop(&mut self) {
        unsafe { zet_speaker_close(self.0.as_ptr()) };
    }
}
