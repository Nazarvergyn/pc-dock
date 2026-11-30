package com.device.media

/** Возвращает громкость, которую сохранила предыдущая версия компаньона. */
internal class MusicVolume(
    private val set: (Int) -> Unit,
    private val load: () -> Int?,
    private val clear: () -> Boolean,
) {
    fun restore() {
        val volume = load() ?: return
        set(volume)
        check(clear()) { "Не удалось очистить сохранённую громкость музыки" }
    }
}
