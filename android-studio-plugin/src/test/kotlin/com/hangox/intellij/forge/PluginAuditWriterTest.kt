package com.hangox.intellij.forge

import java.nio.file.Files
import java.nio.file.Path
import kotlin.io.path.exists
import kotlin.io.path.readLines
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNotNull
import kotlin.test.assertNull
import kotlin.test.assertTrue

class PluginAuditWriterTest {
    @Test
    fun `both properties create a valid NDJSON audit file`() {
        val outputDir = Files.createTempDirectory("forge-audit")
        try {
            val writer = PluginAuditWriter.create(
                runId = "run_example",
                outputDir = outputDir.toString(),
                nowMillis = { 1_725_033_600_000 },
            )

            assertNotNull(writer)
            writer.emit(PluginAuditEvent.PROJECT_SERVICE_STARTED)

            assertEquals(
                listOf(
                    """{"runId":"run_example","seq":1,"timestamp":1725033600000,"event":"project_service_started"}""",
                ),
                outputDir.resolve(PluginAuditWriter.FILE_NAME).readLines(),
            )
        } finally {
            deleteRecursively(outputDir)
        }
    }

    @Test
    fun `missing either property leaves no audit file`() {
        val outputDir = Files.createTempDirectory("forge-audit")
        try {
            assertNull(PluginAuditWriter.create(runId = null, outputDir = outputDir.toString()))
            assertNull(PluginAuditWriter.create(runId = "run_example", outputDir = null))
            assertFalse(outputDir.resolve(PluginAuditWriter.FILE_NAME).exists())
        } finally {
            deleteRecursively(outputDir)
        }
    }

    @Test
    fun `sequence is strictly increasing for one writer`() {
        val outputDir = Files.createTempDirectory("forge-audit")
        try {
            val writer = PluginAuditWriter.create(
                runId = "run_example",
                outputDir = outputDir.toString(),
                nowMillis = { 1 },
            )
            assertNotNull(writer)

            writer.emit(PluginAuditEvent.PROJECT_SERVICE_STARTED)
            writer.emit(PluginAuditEvent.PROJECT_SERVICE_STARTED)

            val lines = outputDir.resolve(PluginAuditWriter.FILE_NAME).readLines()
            assertEquals(2, lines.size)
            assertTrue(lines[0].contains("\"seq\":1"))
            assertTrue(lines[1].contains("\"seq\":2"))
        } finally {
            deleteRecursively(outputDir)
        }
    }

    @Test
    fun `pre-existing file makes writer permanently fail closed without changing old bytes`() {
        val outputDir = Files.createTempDirectory("forge-audit")
        try {
            val auditFile = outputDir.resolve(PluginAuditWriter.FILE_NAME)
            val oldBytes = "old-run\n".encodeToByteArray()
            Files.write(auditFile, oldBytes)
            val writer = PluginAuditWriter.create(runId = "run_example", outputDir = outputDir.toString())
            assertNotNull(writer)

            val firstFailure = runCatching { writer.emit(PluginAuditEvent.PROJECT_SERVICE_STARTED) }.exceptionOrNull()
            val secondFailure = runCatching { writer.emit(PluginAuditEvent.PROJECT_SERVICE_STARTED) }.exceptionOrNull()

            assertNotNull(firstFailure)
            assertNotNull(secondFailure)
            assertTrue(secondFailure.message.orEmpty().contains("fail-closed"))
            assertTrue(Files.readAllBytes(auditFile).contentEquals(oldBytes))
        } finally {
            deleteRecursively(outputDir)
        }
    }

    @Test
    fun `enabled writer rejects a non-absolute output directory`() {
        val error = runCatching {
            PluginAuditWriter.create(runId = "run_example", outputDir = "relative-output")
        }.exceptionOrNull()

        assertNotNull(error)
        assertTrue(error.message.orEmpty().contains(PluginAuditWriter.OUTPUT_DIR_PROPERTY))
    }

    private fun deleteRecursively(path: Path) {
        Files.walk(path).use { paths ->
            paths.sorted(Comparator.reverseOrder()).forEach(Files::deleteIfExists)
        }
    }
}
