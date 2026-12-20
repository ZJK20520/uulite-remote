package com.uulite.remote

import android.view.KeyEvent

/**
 * Maps Android soft/hardware keys, PC virtual keys & ASCII characters to Windows VK + PS/2 Set-1 scancodes.
 */
object KeyMapper {
    data class WinKey(val vk: Int, val scan: Int, val shift: Boolean = false)

    const val VK_CTRL = 0xA2
    const val SCAN_CTRL = 0x1D
    const val VK_SHIFT = 0xA0
    const val SCAN_SHIFT = 0x2A
    const val VK_ALT = 0xA4
    const val SCAN_ALT = 0x38
    const val VK_WIN = 0x5B
    const val SCAN_WIN = 0xE05B

    fun mapChar(ch: Char): WinKey? {
        return when (ch) {
            in 'a'..'z' -> WinKey(0x41 + (ch - 'a'), letterScan(ch))
            in 'A'..'Z' -> {
                val lower = ch.lowercaseChar()
                WinKey(0x41 + (lower - 'a'), letterScan(lower), shift = true)
            }
            in '1'..'9' -> WinKey(0x31 + (ch - '1'), 0x02 + (ch - '1'))
            '0' -> WinKey(0x30, 0x0B)
            ' ' -> WinKey(0x20, 0x39)
            '\n', '\r' -> WinKey(0x0D, 0x1C)
            '\t' -> WinKey(0x09, 0x0F)
            '-' -> WinKey(0xBD, 0x0C)
            '_' -> WinKey(0xBD, 0x0C, shift = true)
            '=' -> WinKey(0xBB, 0x0D)
            '+' -> WinKey(0xBB, 0x0D, shift = true)
            '[' -> WinKey(0xDB, 0x1A)
            '{' -> WinKey(0xDB, 0x1A, shift = true)
            ']' -> WinKey(0xDD, 0x1B)
            '}' -> WinKey(0xDD, 0x1B, shift = true)
            '\\' -> WinKey(0xDC, 0x2B)
            '|' -> WinKey(0xDC, 0x2B, shift = true)
            ';' -> WinKey(0xBA, 0x27)
            ':' -> WinKey(0xBA, 0x27, shift = true)
            '\'' -> WinKey(0xDE, 0x28)
            '"' -> WinKey(0xDE, 0x28, shift = true)
            ',' -> WinKey(0xBC, 0x33)
            '<' -> WinKey(0xBC, 0x33, shift = true)
            '.' -> WinKey(0xBE, 0x34)
            '>' -> WinKey(0xBE, 0x34, shift = true)
            '/' -> WinKey(0xBF, 0x35)
            '?' -> WinKey(0xBF, 0x35, shift = true)
            '`' -> WinKey(0xC0, 0x29)
            '~' -> WinKey(0xC0, 0x29, shift = true)
            '!' -> WinKey(0x31, 0x02, shift = true)
            '@' -> WinKey(0x32, 0x03, shift = true)
            '#' -> WinKey(0x33, 0x04, shift = true)
            '$' -> WinKey(0x34, 0x05, shift = true)
            '%' -> WinKey(0x35, 0x06, shift = true)
            '^' -> WinKey(0x36, 0x07, shift = true)
            '&' -> WinKey(0x37, 0x08, shift = true)
            '*' -> WinKey(0x38, 0x09, shift = true)
            '(' -> WinKey(0x39, 0x0A, shift = true)
            ')' -> WinKey(0x30, 0x0B, shift = true)
            else -> null
        }
    }

    fun mapSpecialName(name: String): WinKey? = when (name) {
        "Esc" -> WinKey(0x1B, 0x01)
        "Tab" -> WinKey(0x09, 0x0F)
        "Caps" -> WinKey(0x14, 0x3A)
        "Enter" -> WinKey(0x0D, 0x1C)
        "Space" -> WinKey(0x20, 0x39)
        "Bksp" -> WinKey(0x08, 0x0E)
        "PrtScr" -> WinKey(0x2C, 0xE037)
        "ScrLk" -> WinKey(0x91, 0x46)
        "Pause" -> WinKey(0x13, 0xE11D)
        "Ins" -> WinKey(0x2D, 0xE052)
        "Del" -> WinKey(0x2E, 0xE053)
        "Home" -> WinKey(0x24, 0xE047)
        "End" -> WinKey(0x23, 0xE04F)
        "PgUp" -> WinKey(0x21, 0xE049)
        "PgDn" -> WinKey(0x22, 0xE051)
        "Up" -> WinKey(0x26, 0xE048)
        "Down" -> WinKey(0x28, 0xE050)
        "Left" -> WinKey(0x25, 0xE04B)
        "Right" -> WinKey(0x27, 0xE04D)
        "F1" -> WinKey(0x70, 0x3B)
        "F2" -> WinKey(0x71, 0x3C)
        "F3" -> WinKey(0x72, 0x3D)
        "F4" -> WinKey(0x73, 0x3E)
        "F5" -> WinKey(0x74, 0x3F)
        "F6" -> WinKey(0x75, 0x40)
        "F7" -> WinKey(0x76, 0x41)
        "F8" -> WinKey(0x77, 0x42)
        "F9" -> WinKey(0x78, 0x43)
        "F10" -> WinKey(0x79, 0x44)
        "F11" -> WinKey(0x7A, 0x57)
        "F12" -> WinKey(0x7B, 0x58)
        else -> if (name.length == 1) mapChar(name[0]) else null
    }

    fun mapAndroidKeyCode(keyCode: Int): WinKey? = when (keyCode) {
        in KeyEvent.KEYCODE_A..KeyEvent.KEYCODE_Z -> mapChar('a' + (keyCode - KeyEvent.KEYCODE_A))
        in KeyEvent.KEYCODE_0..KeyEvent.KEYCODE_9 -> mapChar('0' + (keyCode - KeyEvent.KEYCODE_0))
        in KeyEvent.KEYCODE_F1..KeyEvent.KEYCODE_F12 -> mapSpecialName("F${keyCode - KeyEvent.KEYCODE_F1 + 1}")
        KeyEvent.KEYCODE_CTRL_LEFT -> WinKey(VK_CTRL, SCAN_CTRL)
        KeyEvent.KEYCODE_CTRL_RIGHT -> WinKey(0xA3, 0xE01D)
        KeyEvent.KEYCODE_SHIFT_LEFT -> WinKey(VK_SHIFT, SCAN_SHIFT)
        KeyEvent.KEYCODE_SHIFT_RIGHT -> WinKey(0xA1, 0x36)
        KeyEvent.KEYCODE_ALT_LEFT -> WinKey(VK_ALT, SCAN_ALT)
        KeyEvent.KEYCODE_ALT_RIGHT -> WinKey(0xA5, 0xE038)
        KeyEvent.KEYCODE_META_LEFT -> WinKey(VK_WIN, SCAN_WIN)
        KeyEvent.KEYCODE_META_RIGHT -> WinKey(0x5C, 0xE05C)
        KeyEvent.KEYCODE_SPACE -> mapSpecialName("Space")
        KeyEvent.KEYCODE_INSERT -> mapSpecialName("Ins")
        KeyEvent.KEYCODE_CAPS_LOCK -> mapSpecialName("Caps")
        KeyEvent.KEYCODE_MINUS -> mapChar('-')
        KeyEvent.KEYCODE_EQUALS -> mapChar('=')
        KeyEvent.KEYCODE_LEFT_BRACKET -> mapChar('[')
        KeyEvent.KEYCODE_RIGHT_BRACKET -> mapChar(']')
        KeyEvent.KEYCODE_BACKSLASH -> WinKey(0xDC, 0x2B)
        KeyEvent.KEYCODE_SEMICOLON -> mapChar(';')
        KeyEvent.KEYCODE_APOSTROPHE -> WinKey(0xDE, 0x28)
        KeyEvent.KEYCODE_COMMA -> mapChar(',')
        KeyEvent.KEYCODE_PERIOD -> mapChar('.')
        KeyEvent.KEYCODE_SLASH -> mapChar('/')
        KeyEvent.KEYCODE_GRAVE -> WinKey(0xC0, 0x29)
        KeyEvent.KEYCODE_DEL -> WinKey(0x08, 0x0E)
        KeyEvent.KEYCODE_FORWARD_DEL -> WinKey(0x2E, 0xE053)
        KeyEvent.KEYCODE_ENTER -> WinKey(0x0D, 0x1C)
        KeyEvent.KEYCODE_NUMPAD_ENTER -> WinKey(0x0D, 0xE01C)
        KeyEvent.KEYCODE_TAB -> WinKey(0x09, 0x0F)
        KeyEvent.KEYCODE_ESCAPE -> WinKey(0x1B, 0x01)
        KeyEvent.KEYCODE_DPAD_UP -> WinKey(0x26, 0xE048)
        KeyEvent.KEYCODE_DPAD_DOWN -> WinKey(0x28, 0xE050)
        KeyEvent.KEYCODE_DPAD_LEFT -> WinKey(0x25, 0xE04B)
        KeyEvent.KEYCODE_DPAD_RIGHT -> WinKey(0x27, 0xE04D)
        KeyEvent.KEYCODE_MOVE_HOME -> WinKey(0x24, 0xE047)
        KeyEvent.KEYCODE_MOVE_END -> WinKey(0x23, 0xE04F)
        KeyEvent.KEYCODE_PAGE_UP -> WinKey(0x21, 0xE049)
        KeyEvent.KEYCODE_PAGE_DOWN -> WinKey(0x22, 0xE051)
        else -> null
    }

    fun sendTap(handle: Long, wk: WinKey) {
        if (wk.shift) NativeBridge.nativeSendKey(handle, VK_SHIFT, SCAN_SHIFT, true)
        NativeBridge.nativeSendKey(handle, wk.vk, wk.scan, true)
        NativeBridge.nativeSendKey(handle, wk.vk, wk.scan, false)
        if (wk.shift) NativeBridge.nativeSendKey(handle, VK_SHIFT, SCAN_SHIFT, false)
    }

    fun sendWithModifiers(
        handle: Long,
        wk: WinKey,
        ctrl: Boolean,
        shift: Boolean,
        alt: Boolean,
        win: Boolean
    ) {
        val effShift = shift || wk.shift
        if (ctrl) NativeBridge.nativeSendKey(handle, VK_CTRL, SCAN_CTRL, true)
        if (effShift) NativeBridge.nativeSendKey(handle, VK_SHIFT, SCAN_SHIFT, true)
        if (alt) NativeBridge.nativeSendKey(handle, VK_ALT, SCAN_ALT, true)
        if (win) NativeBridge.nativeSendKey(handle, VK_WIN, SCAN_WIN, true)
        NativeBridge.nativeSendKey(handle, wk.vk, wk.scan, true)
        NativeBridge.nativeSendKey(handle, wk.vk, wk.scan, false)
        if (win) NativeBridge.nativeSendKey(handle, VK_WIN, SCAN_WIN, false)
        if (alt) NativeBridge.nativeSendKey(handle, VK_ALT, SCAN_ALT, false)
        if (effShift) NativeBridge.nativeSendKey(handle, VK_SHIFT, SCAN_SHIFT, false)
        if (ctrl) NativeBridge.nativeSendKey(handle, VK_CTRL, SCAN_CTRL, false)
    }

    fun sendCombo(handle: Long, name: String) {
        val seq: List<Triple<Int, Int, Boolean>> = when (name) {
            "esc" -> listOf(Triple(0x1B, 0x01, true), Triple(0x1B, 0x01, false))
            "caps" -> listOf(Triple(0x14, 0x3A, true), Triple(0x14, 0x3A, false))
            "win" -> listOf(Triple(VK_WIN, SCAN_WIN, true), Triple(VK_WIN, SCAN_WIN, false))
            "win_d" -> listOf(
                Triple(VK_WIN, SCAN_WIN, true), Triple(0x44, 0x20, true),
                Triple(0x44, 0x20, false), Triple(VK_WIN, SCAN_WIN, false)
            )
            "win_tab" -> listOf(
                Triple(VK_WIN, SCAN_WIN, true), Triple(0x09, 0x0F, true),
                Triple(0x09, 0x0F, false), Triple(VK_WIN, SCAN_WIN, false)
            )
            "win_l" -> listOf(
                Triple(VK_WIN, SCAN_WIN, true), Triple(0x4C, 0x26, true),
                Triple(0x4C, 0x26, false), Triple(VK_WIN, SCAN_WIN, false)
            )
            "alt_tab" -> listOf(
                Triple(VK_ALT, SCAN_ALT, true), Triple(0x09, 0x0F, true),
                Triple(0x09, 0x0F, false), Triple(VK_ALT, SCAN_ALT, false)
            )
            "ctrl_c" -> listOf(
                Triple(VK_CTRL, SCAN_CTRL, true), Triple(0x43, 0x2E, true),
                Triple(0x43, 0x2E, false), Triple(VK_CTRL, SCAN_CTRL, false)
            )
            "ctrl_v" -> listOf(
                Triple(VK_CTRL, SCAN_CTRL, true), Triple(0x56, 0x2F, true),
                Triple(0x56, 0x2F, false), Triple(VK_CTRL, SCAN_CTRL, false)
            )
            "ctrl_x" -> listOf(
                Triple(VK_CTRL, SCAN_CTRL, true), Triple(0x58, 0x2D, true),
                Triple(0x58, 0x2D, false), Triple(VK_CTRL, SCAN_CTRL, false)
            )
            "ctrl_a" -> listOf(
                Triple(VK_CTRL, SCAN_CTRL, true), Triple(0x41, 0x1E, true),
                Triple(0x41, 0x1E, false), Triple(VK_CTRL, SCAN_CTRL, false)
            )
            "ctrl_z" -> listOf(
                Triple(VK_CTRL, SCAN_CTRL, true), Triple(0x5A, 0x2C, true),
                Triple(0x5A, 0x2C, false), Triple(VK_CTRL, SCAN_CTRL, false)
            )
            "ctrl_s" -> listOf(
                Triple(VK_CTRL, SCAN_CTRL, true), Triple(0x53, 0x1F, true),
                Triple(0x53, 0x1F, false), Triple(VK_CTRL, SCAN_CTRL, false)
            )
            "alt_f4" -> listOf(
                Triple(VK_ALT, SCAN_ALT, true), Triple(0x73, 0x3E, true),
                Triple(0x73, 0x3E, false), Triple(VK_ALT, SCAN_ALT, false)
            )
            "taskmgr" -> listOf(
                Triple(VK_CTRL, SCAN_CTRL, true), Triple(VK_SHIFT, SCAN_SHIFT, true), Triple(0x1B, 0x01, true),
                Triple(0x1B, 0x01, false), Triple(VK_SHIFT, SCAN_SHIFT, false), Triple(VK_CTRL, SCAN_CTRL, false)
            )
            else -> emptyList()
        }
        for ((vk, scan, down) in seq) {
            NativeBridge.nativeSendKey(handle, vk, scan, down)
        }
    }

    private fun letterScan(ch: Char): Int = when (ch) {
        'q' -> 0x10; 'w' -> 0x11; 'e' -> 0x12; 'r' -> 0x13; 't' -> 0x14; 'y' -> 0x15
        'u' -> 0x16; 'i' -> 0x17; 'o' -> 0x18; 'p' -> 0x19; 'a' -> 0x1E; 's' -> 0x1F
        'd' -> 0x20; 'f' -> 0x21; 'g' -> 0x22; 'h' -> 0x23; 'j' -> 0x24; 'k' -> 0x25
        'l' -> 0x26; 'z' -> 0x2C; 'x' -> 0x2D; 'c' -> 0x2E; 'v' -> 0x2F; 'b' -> 0x30
        'n' -> 0x31; 'm' -> 0x32
        else -> 0
    }
}
