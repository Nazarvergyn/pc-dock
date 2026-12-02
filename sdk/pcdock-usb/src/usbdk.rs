//! Windows: libusb через драйвер UsbDk, если он установлен.
//!
//! Без UsbDk libusb в Windows открывает только устройства с драйвером WinUSB. Телефон в режиме аксессуара
//! (18D1:2D00/2D01) такого драйвера не имеет: handshake проходит (его шлют через интерфейс adb с WinUSB),
//! а открыть аксессуар потом нельзя — телефон застревает в этом режиме без adb и без pc-dock. UsbDk открывает
//! любое USB-устройство без замены драйверов, поэтому включаем его до создания первого контекста libusb.
//! На других ОС ничего не делает.

#[cfg(windows)]
static ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Включить UsbDk для всех следующих контекстов libusb (один раз за процесс; если UsbDk поставили позже —
/// пробуем снова при следующем вызове). true — libusb работает через UsbDk.
pub fn prefer_usbdk() -> bool {
    #[cfg(windows)]
    {
        use std::sync::atomic::Ordering;
        if ON.load(Ordering::SeqCst) {
            return true;
        }
        use rusb::ffi::{constants::LIBUSB_OPTION_USE_USBDK, libusb_exit, libusb_init, libusb_set_option};
        // SAFETY: пробный контекст создаётся и закрывается здесь же; libusb_set_option с NULL задаёт параметр по
        // умолчанию для всех следующих контекстов (libusb ≥ 1.0.27, vendored). Ставим его, только если пробный
        // контекст смог включить UsbDk: иначе ни один новый контекст не создался бы.
        let ok = unsafe {
            let mut ctx = std::ptr::null_mut();
            if libusb_init(&mut ctx) != 0 {
                false
            } else {
                let ok = libusb_set_option(ctx, LIBUSB_OPTION_USE_USBDK) == 0;
                libusb_exit(ctx);
                ok && libusb_set_option(std::ptr::null_mut(), LIBUSB_OPTION_USE_USBDK) == 0
            }
        };
        if ok {
            ON.store(true, Ordering::SeqCst);
        }
        ok
    }
    #[cfg(not(windows))]
    false
}

/// libusb уже работает через UsbDk (Windows). На других ОС — false.
pub fn usbdk_active() -> bool {
    #[cfg(windows)]
    {
        ON.load(std::sync::atomic::Ordering::SeqCst)
    }
    #[cfg(not(windows))]
    false
}

/// Контекст libusb; в Windows перед ним — попытка включить UsbDk.
pub(crate) fn context() -> rusb::Result<rusb::Context> {
    prefer_usbdk();
    rusb::Context::new()
}
