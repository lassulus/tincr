package io.thalheim.tincr

import java.io.File
import java.nio.file.Files
import org.junit.Assert.assertEquals
import org.junit.Test

class TincConfTest {
    private fun dir(conf: String, host: String = ""): File {
        val dir = Files.createTempDirectory("tincconf").toFile()
        File(dir, "tinc.conf").writeText(conf)
        File(dir, "hosts").mkdirs()
        File(dir, "hosts/phone").writeText(host)
        return dir
    }

    @Test
    fun portsAnAppMayNotBindAreReplaced() {
        val random = listOf("Port=0")
        assertEquals(random, TincConf.options(dir("Name = phone\n")))
        assertEquals(random, TincConf.options(dir("Name = phone\n", "Port = 655\n")))
        assertEquals(random, TincConf.options(dir("Port 443\nName phone\n", "\nPort = 12655\n")))
        assertEquals(random, TincConf.options(dir("Name = phone\n", "Port = tinc\n")))
    }

    @Test
    fun otherPortsAreKept() {
        // tincd takes the entry on the earlier line, whichever file it is in.
        assertEquals(emptyList<String>(), TincConf.options(dir("Name phone\nPort 443\n", "Port = 12655\n")))
        assertEquals(emptyList<String>(), TincConf.options(dir("Name = phone\nPort = 12655\n")))
        assertEquals(emptyList<String>(), TincConf.options(dir("name=phone\n", "port=12655\n")))
        assertEquals(emptyList<String>(), TincConf.options(dir("Name = phone\n", "Port = 0\n")))
    }
}
