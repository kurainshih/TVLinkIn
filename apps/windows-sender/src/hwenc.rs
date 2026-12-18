//! 影像編碼器選擇（規格書 Phase 2「硬體編碼」）：
//! 優先用顯示卡的 Media Foundation 硬體編碼器（H.264 / HEVC），失敗時退回 OpenH264 軟體編碼。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use cast_core::media::MediaPacket;
use cast_mirror::video::{EncodeError, Encoder, OpenH264Encoder, VideoConfig};
use cast_protocol::control::VideoCodec;

/// 硬體編碼器連續這麼多張都沒有輸出，就當它壞了。
const NO_OUTPUT_LIMIT: u64 = 45;

/// 這台電腦有沒有這種格式的顯示卡編碼器；有的話回傳它的名稱。
pub fn probe(codec: VideoCodec) -> Option<String> {
    #[cfg(windows)]
    {
        mf::probe(codec)
    }
    #[cfg(not(windows))]
    {
        let _ = codec;
        None
    }
}

/// 建立編碼器，回傳編碼器與給使用者看的名稱。
///
/// `failed` 會在 HEVC 硬體編碼中途失敗時設為 true（HEVC 沒有軟體備援，需要重新開始鏡像）。
pub fn create(
    config: VideoConfig,
    codec: VideoCodec,
    prefer_hardware: bool,
    failed: Arc<AtomicBool>,
) -> Result<(Box<dyn Encoder>, String), String> {
    if prefer_hardware || codec == VideoCodec::Hevc {
        match hardware(config, codec) {
            Ok((enc, name)) => {
                let label = format!("顯示卡編碼（{name}）");
                return Ok((
                    Box::new(Guarded {
                        inner: enc,
                        codec,
                        config,
                        failed,
                        software: false,
                        since_output: 0,
                    }),
                    label,
                ));
            }
            Err(e) => {
                tracing::warn!(error = %e, ?codec, "hardware encoder unavailable");
                if codec == VideoCodec::Hevc {
                    return Err(format!("無法啟動顯示卡 HEVC 編碼器：{e}"));
                }
            }
        }
    }
    let enc = OpenH264Encoder::new(config).map_err(|e| e.to_string())?;
    Ok((Box::new(enc), "軟體編碼（OpenH264）".into()))
}

#[cfg(windows)]
fn hardware(config: VideoConfig, codec: VideoCodec) -> Result<(Box<dyn Encoder>, String), String> {
    let enc = mf::MfEncoder::new(config, codec).map_err(|e| e.to_string())?;
    let name = enc.name.clone();
    Ok((Box::new(enc), name))
}

#[cfg(not(windows))]
fn hardware(_: VideoConfig, _: VideoCodec) -> Result<(Box<dyn Encoder>, String), String> {
    Err("只有 Windows 有顯示卡編碼".into())
}

/// 包住硬體編碼器：出錯或一直沒輸出時，H.264 改用 OpenH264 繼續，HEVC 則回報失敗。
struct Guarded {
    inner: Box<dyn Encoder>,
    codec: VideoCodec,
    config: VideoConfig,
    failed: Arc<AtomicBool>,
    software: bool,
    since_output: u64,
}

impl Guarded {
    fn give_up(&mut self, why: &str) -> Result<(), EncodeError> {
        tracing::warn!(why, "hardware encoder failed");
        if self.codec == VideoCodec::H264 {
            self.inner = Box::new(OpenH264Encoder::new(self.config)?);
            self.software = true;
            self.since_output = 0;
            Ok(())
        } else {
            self.failed.store(true, Ordering::Relaxed);
            Err(EncodeError::Codec(why.to_string()))
        }
    }
}

impl Encoder for Guarded {
    fn encode(
        &mut self,
        i420: &[u8],
        timestamp_us: u64,
        force_keyframe: bool,
    ) -> Result<Vec<MediaPacket>, EncodeError> {
        if self.failed.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }
        match self.inner.encode(i420, timestamp_us, force_keyframe) {
            Ok(p) if self.software => Ok(p),
            Ok(p) => {
                if p.is_empty() {
                    self.since_output += 1;
                    if self.since_output >= NO_OUTPUT_LIMIT {
                        self.give_up("no output")?;
                        return self.inner.encode(i420, timestamp_us, true);
                    }
                } else {
                    self.since_output = 0;
                }
                Ok(p)
            }
            Err(e) if !self.software => {
                self.give_up(&e.to_string())?;
                self.inner.encode(i420, timestamp_us, true)
            }
            Err(e) => Err(e),
        }
    }

    fn set_bitrate(&mut self, bps: u32) {
        self.config.bitrate_bps = bps;
        self.inner.set_bitrate(bps);
    }
}

#[cfg(windows)]
mod mf {
    use std::mem::ManuallyDrop;
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    use cast_core::media::MediaPacket;
    use cast_mirror::annexb;
    use cast_mirror::video::{EncodeError, Encoder, VideoConfig};
    use cast_protocol::control::VideoCodec;
    use windows::core::{Interface, GUID, PWSTR};
    use windows::Win32::Foundation::VARIANT_TRUE;
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};
    use windows::Win32::System::Variant::{
        VARENUM, VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4,
    };

    type WinResult<T> = windows::core::Result<T>;

    fn subtype(codec: VideoCodec) -> GUID {
        match codec {
            VideoCodec::H264 => MFVideoFormat_H264,
            VideoCodec::Hevc => MFVideoFormat_HEVC,
        }
    }

    /// 每個執行緒都要初始化 COM；整個程式只要呼叫一次 MFStartup。
    fn init() -> WinResult<()> {
        static STARTUP: OnceLock<Result<(), String>> = OnceLock::new();
        // 已經初始化過（或模式不同）都不影響使用 MF。
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        STARTUP
            .get_or_init(|| {
                unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.map_err(|e| e.to_string())
            })
            .clone()
            .map_err(|e| windows::core::Error::new(windows::core::HRESULT(-1), e))
    }

    fn activates(codec: VideoCodec) -> WinResult<Vec<IMFActivate>> {
        init()?;
        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: subtype(codec),
        };
        let mut ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                Some(&output),
                &mut ptr,
                &mut count,
            )?;
        }
        if ptr.is_null() {
            return Ok(Vec::new());
        }
        let list = unsafe { std::slice::from_raw_parts_mut(ptr, count as usize) }
            .iter_mut()
            .filter_map(Option::take)
            .collect();
        unsafe { CoTaskMemFree(Some(ptr as *const _)) };
        Ok(list)
    }

    fn friendly_name(a: &IMFActivate) -> String {
        let mut p = PWSTR::null();
        let mut len = 0u32;
        unsafe {
            if a.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut p, &mut len)
                .is_ok()
            {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const _));
                if !s.is_empty() {
                    return s;
                }
            }
        }
        "硬體編碼器".into()
    }

    pub fn probe(codec: VideoCodec) -> Option<String> {
        activates(codec).ok()?.first().map(friendly_name)
    }

    fn variant(vt: VARENUM, value: VARIANT_0_0_0) -> VARIANT {
        VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                    vt,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: value,
                }),
            },
        }
    }

    fn var_u32(v: u32) -> VARIANT {
        variant(VT_UI4, VARIANT_0_0_0 { ulVal: v })
    }

    fn var_true() -> VARIANT {
        variant(
            VT_BOOL,
            VARIANT_0_0_0 {
                boolVal: VARIANT_TRUE,
            },
        )
    }

    pub struct MfEncoder {
        pub name: String,
        codec: VideoCodec,
        config: VideoConfig,
        activate: IMFActivate,
        transform: IMFTransform,
        api: Option<ICodecAPI>,
        events: Option<IMFMediaEventGenerator>,
        need_input: u32,
        nv12: Vec<u8>,
        params: Vec<u8>,
        out: Vec<MediaPacket>,
    }

    // MF 物件都是自由執行緒（MTA）；編碼器只在鏡像的編碼執行緒上使用。
    unsafe impl Send for MfEncoder {}

    impl MfEncoder {
        pub fn new(config: VideoConfig, codec: VideoCodec) -> WinResult<Self> {
            let mut last = None;
            for activate in activates(codec)? {
                let name = friendly_name(&activate);
                match Self::open(&activate, config, codec) {
                    Ok((transform, api, events)) => {
                        tracing::info!(%name, ?codec, "hardware encoder ready");
                        let mut enc = Self {
                            name,
                            codec,
                            config,
                            activate,
                            transform,
                            api,
                            events,
                            need_input: 0,
                            nv12: Vec::new(),
                            params: Vec::new(),
                            out: Vec::new(),
                        };
                        enc.load_sequence_header();
                        return Ok(enc);
                    }
                    Err(e) => {
                        tracing::warn!(%name, error = %e, "cannot open hardware encoder");
                        let _ = unsafe { activate.ShutdownObject() };
                        last = Some(e);
                    }
                }
            }
            Err(last.unwrap_or_else(|| {
                windows::core::Error::new(windows::core::HRESULT(-1), "沒有可用的顯示卡編碼器")
            }))
        }

        #[allow(clippy::type_complexity)]
        fn open(
            activate: &IMFActivate,
            c: VideoConfig,
            codec: VideoCodec,
        ) -> WinResult<(
            IMFTransform,
            Option<ICodecAPI>,
            Option<IMFMediaEventGenerator>,
        )> {
            unsafe {
                let transform: IMFTransform = activate.ActivateObject()?;
                let attrs = transform.GetAttributes()?;
                let is_async = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
                if is_async {
                    attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                }
                let size = (u64::from(c.width) << 32) | u64::from(c.height);
                let rate = (u64::from(c.fps.max(1)) << 32) | 1;

                let out = MFCreateMediaType()?;
                out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                out.SetGUID(&MF_MT_SUBTYPE, &subtype(codec))?;
                out.SetUINT32(&MF_MT_AVG_BITRATE, c.bitrate_bps.max(100_000))?;
                out.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
                out.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
                out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
                out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                let profile = match codec {
                    VideoCodec::H264 => eAVEncH264VProfile_Main.0 as u32,
                    VideoCodec::Hevc => eAVEncH265VProfile_Main_420_8.0 as u32,
                };
                out.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
                transform.SetOutputType(0, &out, 0)?;

                let input = MFCreateMediaType()?;
                input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                input.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
                input.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
                input.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
                input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                transform.SetInputType(0, &input, 0)?;

                // 即時串流：固定碼率、低延遲、不用 B 幀、每 2 秒一張關鍵影格。不支援的設定就略過。
                let api = transform.cast::<ICodecAPI>().ok();
                if let Some(api) = &api {
                    let _ = api.SetValue(
                        &CODECAPI_AVEncCommonRateControlMode,
                        &var_u32(eAVEncCommonRateControlMode_CBR.0 as u32),
                    );
                    let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &var_u32(c.bitrate_bps));
                    let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &var_true());
                    let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &var_u32(c.fps.max(1) * 2));
                    let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &var_u32(0));
                }

                transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
                let events = if is_async {
                    Some(transform.cast::<IMFMediaEventGenerator>()?)
                } else {
                    None
                };
                Ok((transform, api, events))
            }
        }

        /// 有些編碼器只把 SPS/PPS 放在輸出格式裡，先記下來，關鍵影格前補送。
        fn load_sequence_header(&mut self) {
            unsafe {
                let Ok(t) = self.transform.GetOutputCurrentType(0) else {
                    return;
                };
                let Ok(len) = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) else {
                    return;
                };
                let mut buf = vec![0u8; len as usize];
                if t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, None)
                    .is_ok()
                    && !buf.is_empty()
                {
                    let mut cache = Vec::new();
                    // 只取參數集，丟掉其他東西。
                    let _ = annexb::packetize(self.codec, &buf, false, 0, &mut cache);
                    if !cache.is_empty() {
                        self.params = cache;
                    }
                }
            }
        }

        fn input_sample(&self, timestamp_us: u64) -> WinResult<IMFSample> {
            unsafe {
                let len = self.nv12.len() as u32;
                let buffer = MFCreateMemoryBuffer(len)?;
                let mut ptr = std::ptr::null_mut();
                buffer.Lock(&mut ptr, None, None)?;
                std::ptr::copy_nonoverlapping(self.nv12.as_ptr(), ptr, self.nv12.len());
                buffer.Unlock()?;
                buffer.SetCurrentLength(len)?;
                let sample = MFCreateSample()?;
                sample.AddBuffer(&buffer)?;
                sample.SetSampleTime(timestamp_us as i64 * 10)?;
                sample.SetSampleDuration(10_000_000 / i64::from(self.config.fps.max(1)))?;
                Ok(sample)
            }
        }

        /// 取一個輸出封包。回傳 false 表示目前沒有輸出。
        fn take_output(&mut self) -> WinResult<bool> {
            unsafe {
                let info = self.transform.GetOutputStreamInfo(0)?;
                let provides = info.dwFlags
                    & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32
                    != 0;
                let mine = if provides {
                    None
                } else {
                    let size = info.cbSize.max(self.config.width * self.config.height * 2);
                    let s = MFCreateSample()?;
                    s.AddBuffer(&MFCreateMemoryBuffer(size)?)?;
                    Some(s)
                };
                let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(mine),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
                let sample = ManuallyDrop::take(&mut buffers[0].pSample);
                drop(ManuallyDrop::take(&mut buffers[0].pEvents));
                match result {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        let t = self.transform.GetOutputAvailableType(0, 0)?;
                        self.transform.SetOutputType(0, &t, 0)?;
                        self.load_sequence_header();
                        return Ok(true);
                    }
                    Err(e) => return Err(e),
                }
                let Some(sample) = sample else {
                    return Ok(true);
                };
                let buffer = sample.ConvertToContiguousBuffer()?;
                let mut ptr = std::ptr::null_mut();
                let mut len = 0u32;
                buffer.Lock(&mut ptr, None, Some(&mut len))?;
                let data = std::slice::from_raw_parts(ptr, len as usize).to_vec();
                buffer.Unlock()?;
                let keyframe = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
                let ts = (sample.GetSampleTime().unwrap_or(0).max(0) / 10) as u64;
                self.out.extend(annexb::packetize(
                    self.codec,
                    &data,
                    keyframe,
                    ts,
                    &mut self.params,
                ));
                Ok(true)
            }
        }

        /// 非同步編碼器：處理目前所有事件（要輸入、有輸出）。
        fn pump(&mut self) -> WinResult<()> {
            let Some(events) = self.events.clone() else {
                return Ok(());
            };
            loop {
                let ev = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    Ok(ev) => ev,
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                    Err(e) => return Err(e),
                };
                let kind = MF_EVENT_TYPE(unsafe { ev.GetType()? } as i32);
                if kind == METransformNeedInput {
                    self.need_input += 1;
                } else if kind == METransformHaveOutput {
                    self.take_output()?;
                }
            }
        }

        fn encode_frame(&mut self, timestamp_us: u64, force: bool) -> WinResult<()> {
            let sample = self.input_sample(timestamp_us)?;
            if force {
                if let Some(api) = &self.api {
                    let _ = unsafe { api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &var_u32(1)) };
                }
            }
            if self.events.is_some() {
                self.pump()?;
                // 等編碼器要下一張；太久沒要就略過這一張，避免拖住擷取。
                let deadline = Instant::now() + Duration::from_millis(30);
                while self.need_input == 0 && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(1));
                    self.pump()?;
                }
                if self.need_input > 0 {
                    unsafe { self.transform.ProcessInput(0, &sample, 0)? };
                    self.need_input -= 1;
                }
                self.pump()
            } else {
                loop {
                    match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
                        Ok(()) => break,
                        Err(e) if e.code() == MF_E_NOTACCEPTING => {
                            if !self.take_output()? {
                                return Err(e);
                            }
                        }
                        Err(e) => return Err(e),
                    }
                }
                while self.take_output()? {}
                Ok(())
            }
        }
    }

    impl Encoder for MfEncoder {
        fn encode(
            &mut self,
            i420: &[u8],
            timestamp_us: u64,
            force_keyframe: bool,
        ) -> Result<Vec<MediaPacket>, EncodeError> {
            let (w, h) = (self.config.width as usize, self.config.height as usize);
            if i420.len() != w * h + 2 * ((w / 2) * (h / 2)) {
                return Err(EncodeError::BadFrame {
                    got: i420.len(),
                    width: self.config.width,
                    height: self.config.height,
                });
            }
            annexb::i420_to_nv12(i420, w, h, &mut self.nv12);
            self.encode_frame(timestamp_us, force_keyframe)
                .map_err(|e| EncodeError::Codec(e.to_string()))?;
            Ok(std::mem::take(&mut self.out))
        }

        fn set_bitrate(&mut self, bps: u32) {
            self.config.bitrate_bps = bps;
            if let Some(api) = &self.api {
                if let Err(e) =
                    unsafe { api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &var_u32(bps)) }
                {
                    tracing::warn!(error = %e, "cannot change hardware bitrate");
                }
            }
        }
    }

    impl Drop for MfEncoder {
        fn drop(&mut self) {
            unsafe {
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                let _ = self.activate.ShutdownObject();
            }
        }
    }
}
