package com.device.media

internal class MusicVolume(
    private val read: () -> Int,
    private val set: (Int) -> Unit,
    private val load: () -> Int?,
    private val save: (Int?) -> Boolean,
) {
    fun mute() {
        restore()
        check(save(read())) { "Не удалось сохранить громкость музыки" }
        set(0)
    }

    fun restore() {
        val volume = load() ?: return
        set(volume)
        check(save(null)) { "Не удалось очистить сохранённую громкость музыки" }
    }
}
