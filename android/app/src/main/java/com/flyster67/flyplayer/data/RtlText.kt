package com.flyster67.flyplayer.data

fun isRtlText(text: String): Boolean = firstStrongIsRtl(text) ?: false

fun isRtlTrack(title: String, artist: String): Boolean =
    firstStrongIsRtl(title) ?: isRtlText(artist)

private fun firstStrongIsRtl(text: String): Boolean? {
    var index = 0
    while (index < text.length) {
        val cp = Character.codePointAt(text, index)
        if (Character.isLetter(cp)) {
            return cp in 0x0590..0x05FF || cp in 0xFB1D..0xFB4F ||
                cp in 0x0600..0x06FF || cp in 0x0750..0x077F ||
                cp in 0x08A0..0x08FF || cp in 0xFB50..0xFDFF ||
                cp in 0xFE70..0xFEFF
        }
        index += Character.charCount(cp)
    }
    return null
}
