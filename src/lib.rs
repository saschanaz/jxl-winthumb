#![crate_type = "dylib"]
// https://github.com/microsoft/windows-rs/issues/1506
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use jxl::api::{
    AlphaMode, Endianness, Event, ExtraChannel, JxlBasicInfo, JxlBitstreamInput, JxlColorEncoding,
    JxlColorProfile, JxlColorType, JxlDataFormat, JxlDecoder, JxlDecoderOptions, JxlOutputBuffer,
    JxlPixelFormat, VisibleFrameInfo,
};
use std::{
    cell::RefCell,
    io::{BufReader, Seek, SeekFrom},
    rc::Rc,
};
use windows::core::{GUID, HRESULT, Interface, Ref, implement};

mod registry;
mod winstream;
use winstream::WinStream;

use windows as Windows;
use windows::Win32::{
    Foundation::*,
    Graphics::Imaging::*,
    System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IStream},
};

mod dll;
mod guid;

mod properties;
pub use properties::JXLPropertyStore;

mod runner;
use runner::RayonParallelRunner;

pub struct DecodedResult {
    reader: BufReader<WinStream>,
    decoder: JxlDecoder,
    frames: Vec<VisibleFrameInfo>,
    color_type: JxlColorType,
    icc: Option<Rc<Vec<u8>>>,
    width: u32,
    height: u32,
}

fn jxl_error(code: HRESULT) -> impl Fn(jxl::error::Error) -> windows::core::Error {
    move |err| windows::core::Error::new(code, format!("{:?}", err))
}

fn io_error(err: std::io::Error) -> windows::core::Error {
    windows::core::Error::new(WINCODEC_ERR_STREAMREAD, err.to_string())
}

/// Feeds the decoder until `until` matches the emitted event.
pub(crate) fn process_until(
    decoder: &mut JxlDecoder,
    input: &mut dyn JxlBitstreamInput,
    mut buffers: Option<&mut [JxlOutputBuffer]>,
    until: impl Fn(&Event) -> bool,
) -> windows::core::Result<Event> {
    loop {
        let event = decoder
            .process(
                input,
                buffers.as_deref_mut(),
                Some(&mut RayonParallelRunner),
            )
            .map_err(jxl_error(WINCODEC_ERR_BADIMAGE))?;
        if until(&event) {
            return Ok(event);
        }
        match event {
            Event::NeedMoreInput { .. } if input.available_bytes().map_err(io_error)? == 0 => {
                return Err(windows::core::Error::new(
                    WINCODEC_ERR_BADIMAGE,
                    "Unexpected end of input",
                ));
            }
            Event::Complete => {
                return Err(windows::core::Error::new(
                    WINCODEC_ERR_BADIMAGE,
                    "Unexpected end of image",
                ));
            }
            _ => {}
        }
    }
}

fn pixel_format_for(color_type: JxlColorType, basic_info: &JxlBasicInfo) -> JxlPixelFormat {
    JxlPixelFormat {
        color_type,
        color_data_format: Some(JxlDataFormat::U16 {
            endianness: Endianness::native(),
            bit_depth: 16,
        }),
        extra_channel_format: vec![None; basic_info.extra_channels.len()],
    }
}

fn color_type_for(decoder: &JxlDecoder) -> windows::core::Result<JxlColorType> {
    let (Some(basic_info), Some(profile)) =
        (decoder.basic_info(), decoder.embedded_color_profile())
    else {
        panic!(
            "basic info and color profile should be available after basic info event, did we call color_type_for too early?"
        );
    };
    let has_channel = |ty| basic_info.extra_channels.iter().any(|ec| ec.ec_type == ty);
    let has_alpha = has_channel(ExtraChannel::Alpha);
    let is_gray = decoder
        .current_pixel_format()
        .is_some_and(|format| format.color_type.is_grayscale());

    if profile.is_cmyk() && has_channel(ExtraChannel::Black) {
        if has_alpha {
            return Err(windows::core::Error::new(
                WINCODEC_ERR_UNSUPPORTEDPIXELFORMAT,
                "CMYK alpha image is currently not supported",
            ));
        }
        return Ok(JxlColorType::Cmyk);
    }

    Ok(match (is_gray, has_alpha) {
        (true, false) => JxlColorType::Grayscale,
        // WIC doesn't support Graya, but maybe can be emulated with RGBA
        (true, true) => {
            return Err(windows::core::Error::new(
                WINCODEC_ERR_UNSUPPORTEDPIXELFORMAT,
                "Gray alpha image is currently not supported",
            ));
        }
        (false, false) => JxlColorType::Rgb,
        (false, true) => JxlColorType::Rgba,
    })
}

#[derive(Debug, Clone)]
pub struct FrameBuffer {
    pub bytes_per_pixel: usize,
    pub buf: Vec<u8>,
}

impl FrameBuffer {
    pub fn new(width: usize, height: usize, bytes_per_pixel: usize) -> Self {
        Self {
            bytes_per_pixel,
            buf: vec![0u8; width * height * bytes_per_pixel],
        }
    }
}

fn init_color_context(
    icc: Option<&[u8]>,
    ccount: u32,
    ppicolorcontexts: *mut Option<IWICColorContext>,
    pcactualcount: *mut u32,
) -> windows::core::Result<()> {
    unsafe {
        if let Some(icc) = icc
            && let Some(context) = ppicolorcontexts.as_mut()
            && ccount >= 1
        {
            let Some(context) = context.as_mut() else {
                return Err(E_INVALIDARG.into());
            };
            context.InitializeFromMemory(icc)?;
        }
        if !pcactualcount.is_null() {
            *pcactualcount = icc.is_some() as u32;
        }
    }
    Ok(())
}

#[implement(Windows::Win32::Graphics::Imaging::IWICBitmapDecoder)]
#[derive(Default)]
pub struct JXLWICBitmapDecoder {
    decoded: RefCell<Option<DecodedResult>>,
}

impl JXLWICBitmapDecoder {
    pub const CLSID: GUID = GUID::from_u128(0x655896c6_b7d0_4d74_8afb_a02ece3f5e5a);
    pub const CONTAINER_ID: GUID = GUID::from_u128(0x81e337bc_c1d1_4dee_a17c_402041ba9b5e);
}

impl IWICBitmapDecoder_Impl for JXLWICBitmapDecoder_Impl {
    fn QueryCapability(&self, _pistream: Ref<IStream>) -> windows::core::Result<u32> {
        log::trace!("QueryCapability");
        Ok((WICBitmapDecoderCapabilityCanDecodeSomeImages.0
            | WICBitmapDecoderCapabilityCanDecodeAllImages.0) as u32)
    }

    fn Initialize(
        &self,
        pistream: Ref<IStream>,
        _cacheoptions: WICDecodeOptions,
    ) -> windows::core::Result<()> {
        log::trace!("JXLWICBitmapDecoder::Initialize");

        let stream = WinStream::from(pistream.ok()?);
        let mut reader = BufReader::new(stream);

        // Scan the frame headers first to know the frame count and seek targets.
        // This skips the frame data by seeking over it.
        let mut scan_options = JxlDecoderOptions::default();
        scan_options.scan_frames_only = true;
        let mut scanner = JxlDecoder::new(scan_options);
        process_until(&mut scanner, &mut reader, None, |event| {
            *event == Event::Complete
        })?;
        let frames = scanner.scanned_frames().to_vec();

        // Needs to rewind for basic info instead of reading above, because the
        // upcoming lazy frame reads requires basic info to be parsed first.
        // https://searchfox.org/firefox-main/rev/8a7f5001d25b58d4799e19bfed316f872dcc739c/third_party/rust/jxl/src/api/decoder.rs#227
        reader.rewind().map_err(io_error)?;
        let mut options = JxlDecoderOptions::default();
        // WIC wants unpremultiplied alpha
        options.alpha_mode = AlphaMode::Unpremultiplied;
        let mut decoder = JxlDecoder::new(options);
        process_until(&mut decoder, &mut reader, None, |event| {
            *event == Event::BasicInfo
        })?;

        let color_type = color_type_for(&decoder)?;
        let basic_info = decoder
            .basic_info()
            .expect("Decoder said basic info, there should be basic info");
        let (width, height) = basic_info.size;
        decoder
            .set_pixel_format(pixel_format_for(color_type, basic_info))
            .expect("set_pixel_format should not fail right after getting basic info");

        // WIC assumes sRGB when there is no color context
        let srgb = JxlColorProfile::Simple(JxlColorEncoding::srgb(
            color_type == JxlColorType::Grayscale,
        ));
        let icc = decoder
            .output_color_profile()
            .filter(|profile| !profile.same_color_encoding(&srgb))
            .and_then(|profile| profile.try_as_icc())
            .map(|icc| Rc::new(icc.into_owned()));

        self.decoded.replace(Some(DecodedResult {
            reader,
            decoder,
            frames,
            color_type,
            icc,
            width: width as u32,
            height: height as u32,
        }));

        Ok(())
    }

    fn GetContainerFormat(&self) -> windows::core::Result<GUID> {
        log::trace!("JXLWICBitmapDecoder::GetContainerFormat");
        // Randomly generated
        Ok(JXLWICBitmapDecoder::CONTAINER_ID)
    }

    fn GetDecoderInfo(&self) -> windows::core::Result<IWICBitmapDecoderInfo> {
        log::trace!("JXLWICBitmapDecoder::GetDecoderInfo");
        unsafe {
            let factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let component_info = factory.CreateComponentInfo(&JXLWICBitmapDecoder::CLSID)?;
            component_info.cast()
        }
    }

    fn CopyPalette(&self, _pipalette: Ref<IWICPalette>) -> windows::core::Result<()> {
        log::trace!("JXLWICBitmapDecoder::CopyPalette");
        // TODO
        WINCODEC_ERR_PALETTEUNAVAILABLE.ok()
    }

    fn GetMetadataQueryReader(&self) -> windows::core::Result<IWICMetadataQueryReader> {
        log::trace!("JXLWICBitmapDecoder::GetMetadataQueryReader");
        Err(WINCODEC_ERR_UNSUPPORTEDOPERATION.into())
    }

    fn GetPreview(&self) -> windows::core::Result<IWICBitmapSource> {
        log::trace!("JXLWICBitmapDecoder::GetPreview");
        Err(WINCODEC_ERR_UNSUPPORTEDOPERATION.into())
    }

    fn GetColorContexts(
        &self,
        ccount: u32,
        ppicolorcontexts: *mut Option<IWICColorContext>,
        pcactualcount: *mut u32,
    ) -> windows::core::Result<()> {
        let decoded_ref = self.decoded.borrow();

        let Some(decoded) = decoded_ref.as_ref() else {
            return WINCODEC_ERR_NOTINITIALIZED.ok();
        };

        log::trace!(
            "JXLWICBitmapDecoder::GetColorContexts {} {:?} {:?}",
            ccount,
            ppicolorcontexts,
            pcactualcount
        );
        init_color_context(
            decoded.icc.as_deref().map(Vec::as_slice),
            ccount,
            ppicolorcontexts,
            pcactualcount,
        )
    }

    fn GetThumbnail(&self) -> windows::core::Result<IWICBitmapSource> {
        log::trace!("JXLWICBitmapDecoder::GetThumbnail");
        Err(WINCODEC_ERR_CODECNOTHUMBNAIL.into())
    }

    fn GetFrameCount(&self) -> windows::core::Result<u32> {
        let decoded_ref = self.decoded.borrow();
        let Some(decoded) = decoded_ref.as_ref() else {
            return Err(WINCODEC_ERR_NOTINITIALIZED.into());
        };
        let frame_count = decoded.frames.len();

        log::trace!("JXLWICBitmapDecoder::GetFrameCount: {}", frame_count);
        Ok(frame_count as u32)
    }

    fn GetFrame(&self, index: u32) -> windows::core::Result<IWICBitmapFrameDecode> {
        let mut decoded_ref = self.decoded.borrow_mut();
        let Some(decoded) = decoded_ref.as_mut() else {
            return Err(WINCODEC_ERR_NOTINITIALIZED.into());
        };

        log::trace!("[{}/{}]", index, decoded.frames.len());

        let Some(frame) = decoded.frames.get(index as usize) else {
            return Err(WINCODEC_ERR_FRAMEMISSING.into());
        };

        let offset = decoded
            .decoder
            .start_new_frame(frame.seek_target)
            .map_err(jxl_error(WINCODEC_ERR_FRAMEMISSING))?;
        decoded
            .reader
            .seek(SeekFrom::Start(offset))
            .map_err(io_error)?;
        process_until(&mut decoded.decoder, &mut decoded.reader, None, |event| {
            *event == Event::FrameHeader
        })?;

        let width = decoded.width as usize;
        let height = decoded.height as usize;
        let bytes_per_pixel = decoded.color_type.samples_per_pixel() * std::mem::size_of::<u16>();
        let mut fb = FrameBuffer::new(width, height, bytes_per_pixel);
        let mut buffers = [JxlOutputBuffer::new(
            &mut fb.buf,
            height,
            width * bytes_per_pixel,
        )];
        process_until(
            &mut decoded.decoder,
            &mut decoded.reader,
            Some(&mut buffers),
            |event| matches!(event, Event::FrameComplete { .. }),
        )?;

        let frame_decode = JXLWICBitmapFrameDecode::new(
            fb,
            decoded.color_type,
            decoded.icc.clone(),
            decoded.width,
            decoded.height,
        );
        Ok(frame_decode.into())
    }
}

#[implement(Windows::Win32::Graphics::Imaging::IWICBitmapFrameDecode)]
pub struct JXLWICBitmapFrameDecode {
    frame: FrameBuffer,
    color_type: JxlColorType,
    icc: Option<Rc<Vec<u8>>>,
    width: u32,
    height: u32,
}

impl JXLWICBitmapFrameDecode {
    pub fn new(
        frame: FrameBuffer,
        color_type: JxlColorType,
        icc: Option<Rc<Vec<u8>>>,
        width: u32,
        height: u32,
    ) -> Self {
        Self {
            frame,
            color_type,
            icc,
            width,
            height,
        }
    }
}

#[allow(non_snake_case)]
#[allow(clippy::missing_safety_doc)]
impl IWICBitmapSource_Impl for JXLWICBitmapFrameDecode_Impl {
    fn GetSize(&self, puiwidth: *mut u32, puiheight: *mut u32) -> windows::core::Result<()> {
        log::trace!(
            "JXLWICBitmapFrameDecode::GetSize {}x{}",
            self.width,
            self.height
        );
        unsafe {
            *puiwidth = self.width;
            *puiheight = self.height;
        }
        Ok(())
    }

    fn GetPixelFormat(&self) -> windows::core::Result<GUID> {
        log::trace!("JXLWICBitmapFrameDecode::GetPixelFormat");

        // (Note that only Grayscale/Rgb/Rgba/Cmyk is actually used, see color_type_for)
        match self.color_type {
            JxlColorType::Grayscale => Ok(GUID_WICPixelFormat16bppGray),
            // WIC doesn't support Graya, but maybe can be emulated with RGBA
            JxlColorType::GrayscaleAlpha => Err(windows::core::Error::new(
                WINCODEC_ERR_UNSUPPORTEDPIXELFORMAT,
                "Gray alpha image is currently not supported",
            )),
            JxlColorType::Rgb => Ok(GUID_WICPixelFormat48bppRGB),
            JxlColorType::Rgba => Ok(GUID_WICPixelFormat64bppRGBA),
            JxlColorType::Cmyk => Ok(GUID_WICPixelFormat64bppCMYK),
            JxlColorType::Bgr => Ok(GUID_WICPixelFormat48bppBGR),
            JxlColorType::Bgra => Ok(GUID_WICPixelFormat64bppBGRA),
        }
    }

    fn GetResolution(&self, pdpix: *mut f64, pdpiy: *mut f64) -> windows::core::Result<()> {
        log::trace!("JXLWICBitmapFrameDecode::GetResolution");
        // TODO: Does JXL have resolution info?
        unsafe {
            *pdpix = 96f64;
            *pdpiy = 96f64;
        }
        Ok(())
    }

    fn CopyPalette(&self, _pipalette: Ref<IWICPalette>) -> windows::core::Result<()> {
        log::trace!("JXLWICBitmapFrameDecode::CopyPalette");
        WINCODEC_ERR_PALETTEUNAVAILABLE.ok()
    }

    fn CopyPixels(
        &self,
        prc: *const WICRect,
        _cbstride: u32,
        _cbbuffersize: u32,
        pbbuffer: *mut u8,
    ) -> windows::core::Result<()> {
        log::trace!("JXLWICBitmapFrameDecode::CopyPixels");

        let Some(prc) = (unsafe { prc.as_ref() }) else {
            return Err(E_INVALIDARG.into());
        };

        log::trace!("JXLWICBitmapFrameDecode::CopyPixels::WICRect {:?}", prc);

        let bytes_per_pixel = self.frame.bytes_per_pixel;
        let buf = &self.frame.buf;

        for y in prc.Y..(prc.Y + prc.Height) {
            let src_offset = (self.width as i32 * y + prc.X) * (bytes_per_pixel as i32);
            let dst_offset = prc.Width * (y - prc.Y) * (bytes_per_pixel as i32);
            unsafe {
                std::ptr::copy_nonoverlapping(
                    buf.as_ptr().offset(src_offset as isize),
                    pbbuffer.offset(dst_offset as isize),
                    (prc.Width as usize) * bytes_per_pixel,
                );
            }
        }

        Ok(())
    }
}

impl IWICBitmapFrameDecode_Impl for JXLWICBitmapFrameDecode_Impl {
    fn GetMetadataQueryReader(&self) -> windows::core::Result<IWICMetadataQueryReader> {
        log::trace!("JXLWICBitmapFrameDecode::GetMetadataQueryReader");
        Err(WINCODEC_ERR_UNSUPPORTEDOPERATION.into())
    }

    fn GetColorContexts(
        &self,
        ccount: u32,
        ppicolorcontexts: *mut Option<IWICColorContext>,
        pcactualcount: *mut u32,
    ) -> windows::core::Result<()> {
        log::trace!(
            "JXLWICBitmapFrameDecode::GetColorContexts {} {:?} {:?}",
            ccount,
            ppicolorcontexts,
            pcactualcount
        );
        init_color_context(
            self.icc.as_deref().map(Vec::as_slice),
            ccount,
            ppicolorcontexts,
            pcactualcount,
        )
    }

    fn GetThumbnail(&self) -> windows::core::Result<IWICBitmapSource> {
        log::trace!("JXLWICBitmapFrameDecode::GetThumbnail");
        Err(WINCODEC_ERR_CODECNOTHUMBNAIL.into())
    }
}
