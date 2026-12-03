use std::io::BufReader;

use windows as Windows;
use windows::Win32::{
    Foundation::*,
    System::Com::{
        IStream,
        StructuredStorage::{
            InitPropVariantFromStringVector, InitPropVariantFromUInt32Vector, PROPVARIANT,
        },
    },
    UI::Shell::PSGUID_IMAGESUMMARYINFORMATION,
    UI::Shell::PropertiesSystem::{
        IInitializeWithStream_Impl, IPropertyStore_Impl, IPropertyStoreCache,
        IPropertyStoreCapabilities_Impl, PSC_READONLY, PSCreateMemoryPropertyStore,
    },
};
use windows::core::{GUID, HRESULT, HSTRING, Interface, PCWSTR, Ref, implement};

use crate::process_until;
use crate::winstream::WinStream;
use jxl::api::{Event, JxlDecoder, JxlDecoderOptions};

#[implement(
    Windows::Win32::UI::Shell::PropertiesSystem::IInitializeWithStream,
    Windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore,
    Windows::Win32::UI::Shell::PropertiesSystem::IPropertyStoreCapabilities
)]
#[derive(Default)]
pub struct JXLPropertyStore {
    props: Option<IPropertyStoreCache>,
}

impl JXLPropertyStore {
    pub const CLSID: GUID = GUID::from_u128(0x95ffe0f8_ab15_4751_a2f3_cfafdbf13664);

    fn get_props(&self) -> windows::core::Result<&IPropertyStoreCache> {
        match self.props {
            Some(ref props) => Ok(props),
            None => Err(windows::core::Error::new(
                WINCODEC_ERR_NOTINITIALIZED,
                "Property store not initialized",
            )),
        }
    }
}

impl IInitializeWithStream_Impl for JXLPropertyStore_Impl {
    fn Initialize(&self, pstream: Ref<IStream>, _grfmode: u32) -> windows::core::Result<()> {
        let stream = WinStream::from(pstream.ok()?);
        let mut reader = BufReader::new(stream);

        let mut decoder = JxlDecoder::new(JxlDecoderOptions::default());
        process_until(&mut decoder, &mut reader, None, |event| {
            *event == Event::BasicInfo
        })?;
        let Some(basic_info) = decoder.basic_info() else {
            return Err(WINCODEC_ERR_NOTINITIALIZED.into());
        };
        let width = basic_info.size.0 as u32;
        let height = basic_info.size.1 as u32;

        unsafe {
            PSCreateMemoryPropertyStore(
                &IPropertyStoreCache::IID,
                &self.props as *const _ as *mut *mut std::ffi::c_void,
            )?
        };

        let Some(props) = self.props.as_ref() else {
            return Err(windows::core::Error::new(
                WINCODEC_ERR_NOTINITIALIZED,
                "Property store not initialized",
            ));
        };

        let variant = unsafe { InitPropVariantFromUInt32Vector(Some(&[width]))? };
        let propkey = PROPERTYKEY {
            fmtid: PSGUID_IMAGESUMMARYINFORMATION,
            pid: 3,
        };
        unsafe { props.SetValueAndState(&propkey, &variant, PSC_READONLY)? };

        let variant = unsafe { InitPropVariantFromUInt32Vector(Some(&[height]))? };
        let propkey = PROPERTYKEY {
            fmtid: PSGUID_IMAGESUMMARYINFORMATION,
            pid: 4,
        };
        unsafe { props.SetValueAndState(&propkey, &variant, PSC_READONLY)? };

        let variant = unsafe {
            InitPropVariantFromStringVector(Some(&[PCWSTR(
                HSTRING::from(format!("{} x {}", width, height)).as_ptr(),
            )]))?
        };
        let propkey = PROPERTYKEY {
            fmtid: PSGUID_IMAGESUMMARYINFORMATION,
            pid: 13,
        };
        unsafe { props.SetValueAndState(&propkey, &variant, PSC_READONLY)? };

        Ok(())
    }
}

impl IPropertyStore_Impl for JXLPropertyStore_Impl {
    fn GetCount(&self) -> windows::core::Result<u32> {
        unsafe { self.get_props()?.GetCount() }
    }

    fn GetAt(&self, iprop: u32, pkey: *mut PROPERTYKEY) -> windows::core::Result<()> {
        unsafe { self.get_props()?.GetAt(iprop, pkey) }
    }

    fn GetValue(&self, key: *const PROPERTYKEY) -> windows::core::Result<PROPVARIANT> {
        unsafe { self.get_props()?.GetValue(key) }
    }

    fn SetValue(
        &self,
        _key: *const PROPERTYKEY,
        _propvar: *const PROPVARIANT,
    ) -> windows::core::Result<()> {
        Err(windows::core::Error::new(
            WINCODEC_ERR_UNSUPPORTEDOPERATION,
            "Setter not supported",
        ))
    }

    fn Commit(&self) -> windows::core::Result<()> {
        Err(windows::core::Error::new(
            WINCODEC_ERR_UNSUPPORTEDOPERATION,
            "Setter not supported",
        ))
    }
}

impl IPropertyStoreCapabilities_Impl for JXLPropertyStore_Impl {
    fn IsPropertyWritable(&self, _key: *const PROPERTYKEY) -> HRESULT {
        // https://learn.microsoft.com/en-us/windows/win32/api/propsys/nf-propsys-ipropertystorecapabilities-ispropertywritable
        S_FALSE
    }
}
