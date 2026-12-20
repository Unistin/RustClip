//! Ton eines einzelnen Programms (samt der Prozesse, die es startet) per Prozess-Loopback:
//! Windows liefert nur, was dieses Programm abspielt, ohne Discord, Musik und Systemtöne.
//! Gibt es ab Windows 10 Version 2004 (Build 19041).
//!
//! Alles hier läuft im Geräte-Thread von audio.rs: öffnen, Pakete abholen, schließen.

use std::mem::ManuallyDrop;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient,
    IAudioClient, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVE_FORMAT_PCM,
    WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{BLOB, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows_core::{HRESULT, IUnknown, Interface, Ref, implement};

/// Format, das wir verlangen: 48 kHz Stereo, 16 Bit. Windows wandelt selbst um
/// (AUTOCONVERTPCM); 16 Bit ist das Format, das Prozess-Loopback überall annimmt.
pub const RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// WASAPI-Puffer: 200 ms, wie beim normalen Loopback (kommt der Thread kurz nicht dran, geht
/// nichts verloren).
const BUFFER_HNS: i64 = 2_000_000;
/// So lange warten wir höchstens darauf, dass Windows das Öffnen bestätigt.
const ACTIVATE_TIMEOUT: Duration = Duration::from_secs(5);

/// Meldet, dass Windows mit dem Öffnen fertig ist (läuft in einem Thread von Windows).
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(mpsc::SyncSender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _operation: Ref<IActivateAudioInterfaceAsyncOperation>) -> windows_core::Result<()> {
        let _ = self.0.try_send(());
        Ok(())
    }
}

/// COM für diesen Thread an und am Ende wieder aus (muss als Letztes fallen).
struct Com;

impl Com {
    fn init() -> Com {
        // S_FALSE (schon an) ist in Ordnung; ein anderes Modell (RPC_E_CHANGED_MODE) kommt in
        // unserem eigenen Geräte-Thread nicht vor.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Com
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

/// Ein Paket vom Gerät: Samples (verschachtelt, Stereo, -1..1), oder Stille mit `frames` Frames.
pub struct Packet<'a> {
    pub samples: Option<&'a [i16]>,
    pub frames: usize,
    /// Windows meldet eine Lücke vor diesem Paket.
    pub discontinuity: bool,
}

/// Der geöffnete Ton eines Programms. Felder in dieser Reihenfolge: COM fällt zuletzt.
pub struct ProcessCapture {
    capture: IAudioCaptureClient,
    client: IAudioClient,
    event: HANDLE,
    _com: Com,
}

fn text(e: windows_core::Error) -> String {
    format!("{} (0x{:08X})", e.message(), e.code().0 as u32)
}

/// Öffnet den Ton des Programms `pid` und seiner Kindprozesse und startet die Aufnahme.
pub fn open(pid: u32) -> Result<ProcessCapture, String> {
    let com = Com::init();
    unsafe {
        let params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };
        // Der PROPVARIANT zeigt nur auf `params` auf dem Stack: Er darf nie freigegeben werden
        // (PropVariantClear würde den Zeiger an CoTaskMemFree geben), daher ManuallyDrop.
        let mut variant = ManuallyDrop::new(PROPVARIANT::default());
        {
            let inner = &mut variant.Anonymous.Anonymous;
            inner.vt = VT_BLOB;
            inner.Anonymous.blob = BLOB {
                cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                pBlobData: &params as *const AUDIOCLIENT_ACTIVATION_PARAMS as *mut u8,
            };
        }
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
        let handler: IActivateAudioInterfaceCompletionHandler = Activated(done_tx).into();
        let operation = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*variant as *const PROPVARIANT),
            &handler,
        )
        .map_err(text)?;
        done_rx.recv_timeout(ACTIVATE_TIMEOUT).map_err(|_| "Windows hat das Öffnen nicht bestätigt".to_string())?;
        let mut result = HRESULT(0);
        let mut unknown: Option<IUnknown> = None;
        operation.GetActivateResult(&mut result, &mut unknown).map_err(text)?;
        result.ok().map_err(text)?;
        let client: IAudioClient =
            unknown.ok_or_else(|| "Windows lieferte kein Audiogerät".to_string())?.cast().map_err(text)?;

        let block_align = (CHANNELS * 2) as u16;
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * block_align as u32,
            nBlockAlign: block_align,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                BUFFER_HNS,
                0,
                &format,
                None,
            )
            .map_err(text)?;
        let capture: IAudioCaptureClient = client.GetService().map_err(text)?;
        let event = CreateEventW(None, false, false, None).map_err(text)?;
        // Erst die übrigen COM-Objekte freigeben: Scheitert gleich SetEventHandle oder Start, fällt
        // `opened` samt COM-Anmeldung weg, und danach darf kein COM-Objekt mehr übrig sein.
        drop(operation);
        drop(handler);
        let opened = ProcessCapture { capture, client, event, _com: com };
        opened.client.SetEventHandle(opened.event).map_err(text)?;
        opened.client.Start().map_err(text)?;
        Ok(opened)
    }
}

impl ProcessCapture {
    /// Holt Pakete ab und gibt sie an `on_packet`, bis `closed` getrennt wird (dann `Ok`) oder
    /// das Gerät einen Fehler meldet (dann `Err`).
    pub fn run(&self, closed: &Receiver<()>, mut on_packet: impl FnMut(Packet)) -> Result<(), String> {
        loop {
            if let Err(TryRecvError::Disconnected) = closed.try_recv() {
                return Ok(());
            }
            // Auch ohne Ton regelmäßig nachsehen, ob wir aufhören sollen.
            let woke = unsafe { WaitForSingleObject(self.event, 100) };
            if woke != WAIT_OBJECT_0 {
                continue;
            }
            loop {
                let size = unsafe { self.capture.GetNextPacketSize() }.map_err(text)?;
                if size == 0 {
                    break;
                }
                let mut data: *mut u8 = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                unsafe { self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None) }.map_err(text)?;
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null();
                let samples = (!silent && frames > 0)
                    .then(|| unsafe { std::slice::from_raw_parts(data as *const i16, frames as usize * CHANNELS) });
                on_packet(Packet {
                    samples,
                    frames: frames as usize,
                    discontinuity: flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0,
                });
                unsafe { self.capture.ReleaseBuffer(frames) }.map_err(text)?;
            }
        }
    }
}

impl Drop for ProcessCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Den Ton des Testprozesses selbst öffnen (der spielt nichts ab, es ist also nichts zu
    /// hören): Öffnen, Starten und Abholen müssen ohne Fehler gehen, Pakete kommen auch in der
    /// Stille laufend (sonst liefe der Ton dem Bild davon), und `run` hört auf, sobald der Sender
    /// wegfällt.
    #[test]
    fn eigenen_prozess_oeffnen_und_wieder_schliessen() {
        let capture = open(std::process::id()).expect("Prozess-Loopback öffnen");
        let (keep_open, closed) = mpsc::channel::<()>();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            drop(keep_open);
        });
        let (mut peak, mut frames) = (0i32, 0usize);
        let started = std::time::Instant::now();
        capture
            .run(&closed, |p| {
                frames += p.frames;
                if let Some(s) = p.samples {
                    peak = peak.max(s.iter().map(|v| (*v as i32).abs()).max().unwrap_or(0));
                }
            })
            .expect("Pakete abholen");
        stopper.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(2), "run hörte nicht auf");
        // 0,4 s bei 48 kHz sind 19 200 Frames; das erste Paket kommt erst nach dem Start.
        assert!(frames >= RATE as usize / 10, "nur {frames} Frames in 0,4 s");
        // Windows rauscht beim Umwandeln ins 16-Bit-Format um ±1 (–90 dB, unhörbar).
        assert!(peak <= 2, "der Testprozess spielt nichts ab, aber Spitze {peak}");
    }
}
