package llc.improv.app.ui

import llc.improv.app.workbook.ModelStore
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import uniffi.improv_android_ffi.AxisOrientation
import uniffi.improv_android_ffi.ImprovMobileEngine
import java.io.File

class ImprovViewModelTest {

    @get:Rule
    val tempFolder = TemporaryFolder()

    private fun newViewModel(): ImprovViewModel =
        ImprovViewModel(
            modelStore = ModelStore(tempFolder.root),
            engineFactory = { ImprovMobileEngine.openOrCreate(it) },
        )

    // ---- Library / lifecycle -----------------------------------------------

    @Test
    fun firstLaunchLandsOnEmptyLibraryNotAModel() {
        val vm = newViewModel()
        assertNull(vm.uiState.value.activeModelId)
        assertFalse(vm.hasOpenModel())
        assertTrue(vm.libraryState.value.workbooks.isEmpty())
        // The spreadsheet state is neutral, not demo-seeded.
        assertEquals("", vm.uiState.value.selectedCellCoordinate)
        assertEquals("", vm.uiState.value.formulaInput)
        assertEquals("", vm.uiState.value.activeViewName)
        assertTrue(vm.uiState.value.rowCategories.isEmpty())
    }

    @Test
    fun createBlankWorkbookSeedsPeriodDepartmentTemplate() {
        val vm = newViewModel()
        vm.createBlankWorkbook("Plan 2027")

        assertNotNull(vm.uiState.value.activeModelId)
        assertTrue(vm.hasOpenModel())
        // Blank starter is Period × Department + a Budget input measure, NOT the
        // sample's Time × Product × Region.
        val catNames = (vm.uiState.value.rowCategories + vm.uiState.value.columnCategories +
            vm.uiState.value.pageCategories).map { it.name }
        assertTrue(catNames.contains("Period"))
        assertTrue(catNames.contains("Department"))
        assertFalse(catNames.contains("Product"))
        assertTrue(vm.uiState.value.measures.any { it.name == "Budget" })
        // The listing now carries a real summary and the model is persisted.
        val entry = vm.libraryState.value.workbooks.single()
        assertEquals("Plan 2027", entry.displayName)
        assertTrue(entry.summary.contains("categories"))
        // Budget takes values, not a formula, so no formula is suggested for it.
        assertEquals("", vm.uiState.value.formulaInput)
    }

    @Test
    fun createSampleWorkbookSeedsTheExampleModel() {
        val vm = newViewModel()
        vm.createSampleWorkbook("Demo")

        val catNames = (vm.uiState.value.rowCategories + vm.uiState.value.columnCategories +
            vm.uiState.value.pageCategories).map { it.name }
        assertTrue(catNames.contains("Time"))
        assertTrue(catNames.contains("Product"))
        assertTrue(catNames.contains("Region"))
        assertEquals(6, vm.uiState.value.measures.size)
        // The view name and formula hint derive from the model, not a literal.
        assertEquals("Time × Product", vm.uiState.value.activeViewName)
        assertTrue(vm.uiState.value.formulaInput.isNotBlank())
    }

    @Test
    fun openAndSwitchBetweenTwoWorkbooksKeepsThemDistinct() {
        val vm = newViewModel()
        vm.createSampleWorkbook("Sample")
        val sampleId = vm.uiState.value.activeModelId!!
        vm.createBlankWorkbook("Blank")
        val blankId = vm.uiState.value.activeModelId!!
        assertTrue(sampleId != blankId)

        // Two workbooks now exist; close and reopen each.
        vm.closeModel()
        assertNull(vm.uiState.value.activeModelId)
        assertEquals(2, vm.libraryState.value.workbooks.size)

        vm.openModel(sampleId)
        assertEquals(sampleId, vm.uiState.value.activeModelId)
        assertTrue(vm.uiState.value.measures.any { it.name == "Margin" })

        vm.openModel(blankId)
        assertEquals(blankId, vm.uiState.value.activeModelId)
        assertTrue(vm.uiState.value.measures.any { it.name == "Budget" })
        assertFalse(vm.uiState.value.measures.any { it.name == "Margin" })
    }

    @Test
    fun renameAndDeleteWorkbook() {
        val vm = newViewModel()
        vm.createBlankWorkbook("Draft")
        val id = vm.uiState.value.activeModelId!!
        vm.closeModel()

        vm.renameWorkbook(id, "Final")
        assertEquals("Final", vm.libraryState.value.workbooks.single().displayName)

        vm.deleteWorkbook(id)
        assertTrue(vm.libraryState.value.workbooks.isEmpty())
    }

    @Test
    fun deletingTheOpenWorkbookClosesItFirst() {
        val vm = newViewModel()
        vm.createBlankWorkbook("Doomed")
        val id = vm.uiState.value.activeModelId!!
        vm.deleteWorkbook(id)
        assertNull(vm.uiState.value.activeModelId)
        assertTrue(vm.libraryState.value.workbooks.isEmpty())
    }

    @Test
    fun openingABlankIdIsIgnored() {
        val vm = newViewModel()
        vm.openModel("   ")
        assertNull(vm.uiState.value.activeModelId)
    }

    /** Replaces [old] with [new], of the same length, throughout the closed workbook [id]. */
    private fun rewriteFile(id: String, old: String, new: String) {
        val file = File(tempFolder.root, "$id.db")
        val text = file.readBytes().toString(Charsets.ISO_8859_1)
        assertTrue(text.contains(old))
        file.writeBytes(text.replace(old, new).toByteArray(Charsets.ISO_8859_1))
    }

    @Test
    fun aWorkbookThatDoesNotLoadShowsAnErrorAndIsNotOverwritten() {
        val vm = newViewModel()
        vm.createBlankWorkbook("Budget 2027")
        val id = vm.uiState.value.activeModelId!!
        vm.onSelectedCellEditBufferChanged("4242")
        vm.commitSelectedCellEdit()
        vm.closeModel()

        // A saved view this build cannot read, as a later release's might be.
        rewriteFile(id, "\"n_rows\":1", "\"n_rows\":x")
        vm.openModel(id)
        assertNull(vm.uiState.value.activeModelId)
        val error = vm.libraryState.value.errorMessage
        assertTrue("error: $error", error.orEmpty().startsWith("Could not open '$id'"))
        assertEquals("Budget 2027", vm.libraryState.value.workbooks.single().displayName)

        rewriteFile(id, "\"n_rows\":x", "\"n_rows\":1")
        vm.openModel(id)
        assertEquals(listOf("Budget"), vm.uiState.value.measures.map { it.name })
        assertEquals("4242", vm.uiState.value.selectedCellFormatted)
    }

    @Test
    fun aWorkbookWhoseFileCannotBeMadeIsNotCreated() {
        // Every path lies in a directory that does not exist, as when the
        // storage refuses the file.
        val vm = ImprovViewModel(
            modelStore = ModelStore(tempFolder.root),
            engineFactory = { ImprovMobileEngine.openOrCreate("$it.missing/workbook.db") },
        )
        vm.createBlankWorkbook("Plan")
        assertNull(vm.uiState.value.activeModelId)
        assertTrue(vm.libraryState.value.errorMessage.orEmpty().startsWith("Could not create 'Plan'"))
        assertTrue(vm.libraryState.value.workbooks.isEmpty())
    }

    // ---- Editing (guarded on an open engine) -------------------------------

    @Test
    fun editingBeforeOpeningAModelIsANoOp() {
        val vm = newViewModel()
        // Every engine-touching call must be inert with no open model.
        vm.selectCell(1, 1)
        vm.submitFormula("X = 1")
        vm.addCategory("C", "a,b", AxisOrientation.ROW)
        vm.commitSelectedCellEdit()
        assertNull(vm.uiState.value.activeModelId)
        assertTrue(vm.uiState.value.rowCategories.isEmpty())
    }

    @Test
    fun pivotCellEditAndFormulaOnTheSampleModel() {
        val vm = newViewModel()
        vm.createSampleWorkbook("Work")

        // Pivot Region to the row axis.
        vm.pivotCategory("Region", AxisOrientation.ROW, 1)
        assertEquals(2, vm.uiState.value.rowCategories.size)
        assertEquals(0, vm.uiState.value.pageCategories.size)

        // Cycle Time Row -> Column.
        val timeTile = vm.uiState.value.rowCategories.first { it.name == "Time" }
        vm.cycleCategoryAxis(timeTile)
        assertTrue(vm.uiState.value.columnCategories.any { it.name == "Time" })

        // Edit an input cell.
        vm.selectCell(0, 0)
        assertFalse(vm.uiState.value.selectedCellIsDerived)
        vm.onSelectedCellEditBufferChanged("1499.0")
        vm.commitSelectedCellEdit()
        assertEquals("1499", vm.uiState.value.selectedCellFormatted)

        // Derived cells refuse a direct edit.
        val derivedRow = vm.uiState.value.viewport.rowHeaders.indices
            .firstOrNull { vm.uiState.value.viewport.cellAt(it, 0)?.isDerived == true } ?: -1
        if (derivedRow >= 0) {
            vm.selectCell(derivedRow, 0)
            assertTrue(vm.uiState.value.selectedCellIsDerived)
            vm.onSelectedCellEditBufferChanged("999")
            vm.commitSelectedCellEdit()
            assertTrue(vm.uiState.value.statusMessage.contains("Derived"))
        }

        // Natural-language formula.
        val before = vm.uiState.value.formulas.size
        vm.onFormulaInputChanged("NetProfit equals Margin minus UnitCost")
        vm.submitFormula()
        assertNull(vm.uiState.value.formulaError)
        assertEquals(before + 1, vm.uiState.value.formulas.size)
    }

    @Test
    fun applyPivotLayoutIsDerivedFromRealCategoryIds() {
        val vm = newViewModel()
        vm.createSampleWorkbook("Work")
        val all = vm.uiState.value.rowCategories + vm.uiState.value.columnCategories +
            vm.uiState.value.pageCategories
        val product = all.first { it.name == "Product" }
        val region = all.first { it.name == "Region" }

        vm.applyPivotLayout(product.id, region.id)
        assertEquals("Product", vm.uiState.value.rowCategories.single().name)
        assertEquals("Region", vm.uiState.value.columnCategories.single().name)
        assertEquals("Product × Region", vm.uiState.value.activeViewName)
        // Everything else fell to the page axis.
        assertTrue(vm.uiState.value.pageCategories.any { it.name == "Time" })
    }

    @Test
    fun analyticsDefaultsToAModelMeasureNotALiteral() {
        val vm = newViewModel()
        vm.createSampleWorkbook("Work")
        // No literal "Margin" default; the active analytics measure is a real one.
        val active = vm.uiState.value.activeAnalyticsMeasure
        assertTrue(active.isNotBlank())
        assertTrue(vm.uiState.value.measures.any { it.name == active })

        vm.selectAnalyticsMeasure("Margin")
        val stats = vm.uiState.value.sliceAnalytics
        assertEquals("Margin", stats.measureName)
        assertEquals(12u, stats.cellCount)
    }

    /** An engine on [real]'s store that counts how often the statistics are computed. */
    private class CountingEngine(real: ImprovMobileEngine) : ImprovMobileEngine(real.uniffiClonePointer()) {
        var analyticsRuns = 0

        override fun getSliceAnalytics(measureName: String) =
            super.getSliceAnalytics(measureName).also { analyticsRuns++ }
    }

    @Test
    fun statisticsAreComputedOnlyWhenTheyCanDiffer() {
        lateinit var engine: CountingEngine
        val vm = ImprovViewModel(
            modelStore = ModelStore(tempFolder.root),
            engineFactory = { path -> ImprovMobileEngine.openOrCreate(path).use { CountingEngine(it) }.also { engine = it } },
        )
        vm.createSampleWorkbook("Work")
        val before = engine.analyticsRuns
        vm.selectCell(0, 1)
        vm.selectCell(0, 2)
        assertEquals(before, engine.analyticsRuns)

        // Another measure, or a new value, has other statistics.
        vm.selectCell(1, 2)
        assertEquals("UnitCost", vm.uiState.value.sliceAnalytics.measureName)
        val sum = vm.uiState.value.sliceAnalytics.sum
        vm.onSelectedCellEditBufferChanged("341")
        vm.selectCell(1, 1)
        assertEquals(sum + 1.0, vm.uiState.value.sliceAnalytics.sum, 1e-9)
    }

    @Test
    fun schemaAuthoringAndCsvRoundTrip() {
        val vm = newViewModel()
        vm.createSampleWorkbook("Work")

        vm.addCategoryItem("Time", "Q5")
        assertEquals(5, vm.uiState.value.rowCategories.first { it.name == "Time" }.items.size)

        vm.addInputMeasure("PromoSpend", "500.0")
        assertTrue(vm.uiState.value.measures.any { it.name == "PromoSpend" })
        vm.deleteMeasure("PromoSpend")
        assertFalse(vm.uiState.value.measures.any { it.name == "PromoSpend" })

        vm.exportMeasureToCsvBuffer("Revenue")
        assertTrue(vm.uiState.value.csvImportExportBuffer.contains("Revenue"))

        vm.onCsvBufferChanged(
            "Time,Product,Region,TargetQuota\nQ1,PixelBook,Americas,220000\nQ2,PixelPhone,EMEA,410000"
        )
        vm.importCsvFromBuffer()
        assertTrue(vm.uiState.value.measures.any { it.name == "TargetQuota" })
    }

    @Test
    fun aChangeThatCouldNotBeSavedStaysOnScreenAndClosingSaysItIsLost() {
        val vm = newViewModel()
        vm.createBlankWorkbook("Shared")
        val id = vm.uiState.value.activeModelId!!
        // Another writer changed the file, so every save of ours is refused.
        ImprovMobileEngine.openOrCreate(File(tempFolder.root, "$id.db").path).use { it.setCellValue(1u, 1u, 5.0) }

        vm.onSelectedCellEditBufferChanged("111")
        vm.commitSelectedCellEdit()
        assertTrue(vm.uiState.value.statusMessage.startsWith("Edit error: not saved"))
        assertEquals("111", vm.uiState.value.selectedCellFormatted)
        vm.pivotCategory("Department", AxisOrientation.PAGE)
        assertTrue(vm.uiState.value.statusMessage.startsWith("Pivot error: not saved"))

        vm.closeModel()
        assertTrue(vm.libraryState.value.errorMessage.orEmpty().startsWith("The last changes are lost"))
    }

    @Test
    fun goingOnEntersTheTypedValue() {
        val vm = newViewModel()
        vm.createBlankWorkbook("Typing")
        val id = vm.uiState.value.activeModelId!!
        vm.onSelectedCellEditBufferChanged("500")
        vm.selectCell(0, 1)
        vm.selectCell(0, 0)
        assertEquals("500", vm.uiState.value.selectedCellFormatted)

        // What is not a number is refused once, and does not keep the user there.
        vm.onSelectedCellEditBufferChanged("5oo")
        vm.selectCell(1, 1)
        assertEquals(0 to 0, vm.uiState.value.run { selectedRow to selectedCol })
        assertTrue(vm.uiState.value.statusMessage.contains("'5oo' is not a number"))
        vm.selectCell(1, 1)
        assertEquals(1 to 1, vm.uiState.value.run { selectedRow to selectedCol })

        // A computed text that ends in a space was not typed.
        vm.submitFormula("Tag = \"a \"")
        vm.selectCell(1, 0)
        assertEquals("a ", vm.uiState.value.selectedCellFormatted)
        vm.selectCell(2, 1)
        assertEquals(2 to 1, vm.uiState.value.run { selectedRow to selectedCol })

        vm.onSelectedCellEditBufferChanged("7")
        vm.closeModel()
        vm.openModel(id)
        assertEquals("500", vm.uiState.value.viewport.cellAt(0, 0)!!.formatted)
        assertEquals("7", vm.uiState.value.viewport.cellAt(2, 1)!!.formatted)
    }

    @Test
    fun aWhatIfIsResetAndNeverStored() {
        val vm = newViewModel()
        vm.createSampleWorkbook("Work")
        val id = vm.uiState.value.activeModelId!!
        assertEquals("1299", vm.uiState.value.selectedCellFormatted)

        vm.applyWhatIfMultiplier("Price", 1.1, "+10% Price")
        assertEquals("1428.9", vm.uiState.value.selectedCellFormatted)
        assertEquals(
            listOf("Price"),
            vm.uiState.value.measures.filter { it.whatIfMultiplier != 1.0 }.map { it.name },
        )
        vm.resetWhatIf()
        assertEquals("1299", vm.uiState.value.selectedCellFormatted)
        assertTrue(vm.uiState.value.measures.all { it.whatIfMultiplier == 1.0 })

        // A value typed under the what-if is refused by Set and entered by Reset.
        vm.applyWhatIfMultiplier("Price", 1.1, "+10% Price")
        vm.onSelectedCellEditBufferChanged("1300")
        vm.commitSelectedCellEdit()
        assertTrue(vm.uiState.value.statusMessage.contains("reset it"))
        vm.onSelectedCellEditBufferChanged("1300")
        vm.resetWhatIf()
        assertEquals("1300", vm.uiState.value.selectedCellFormatted)

        vm.applyWhatIfMultiplier("Price", 1.1, "+10% Price")
        vm.closeModel()
        vm.openModel(id)
        assertEquals("1300", vm.uiState.value.selectedCellFormatted)
    }

    /** Opens a workbook showing 60 customers x 2 measures on rows and 50 months on columns. */
    private fun largeGrid(): ImprovViewModel {
        val vm = newViewModel()
        vm.createBlankWorkbook("Large")
        val rows = (0 until 60).flatMap { c -> (0 until 50).map { m -> "c$c,m$m,${c * 100 + m}" } }
        vm.onCsvBufferChanged("Customer,Month,Amount\n" + rows.joinToString("\n"))
        vm.importCsvFromBuffer()
        val all = vm.uiState.value.run { rowCategories + columnCategories + pageCategories }
        vm.applyPivotLayout(all.first { it.name == "Customer" }.id, all.first { it.name == "Month" }.id)
        return vm
    }

    @Test
    fun everyRowOfALargeGridCanBeShownAndEdited() {
        val vm = largeGrid()
        val state = { vm.uiState.value }
        val shown = { state().run { pageLabel("Rows", firstRow, viewport.rowHeaders.size, viewport.totalRows) } }
        assertEquals("Rows 1 to 100 of 120", shown())
        assertNull(state().run { pageLabel("Columns", firstCol, viewport.colHeaders.size, viewport.totalCols) })

        vm.turnPage(1, 0)
        assertEquals("Rows 101 to 120 of 120", shown())
        vm.selectCell(19, 49)
        val header = state().viewport.rowHeaders[19]
        assertTrue(header, header.endsWith("Amount"))
        vm.onSelectedCellEditBufferChanged("31415")
        // There is no third page, and turning to it changes nothing.
        vm.turnPage(1, 0)
        assertEquals("31415", state().selectedCellEditBuffer)
        vm.turnPage(-1, 0)
        assertEquals("Rows 1 to 100 of 120", shown())
        assertFalse(state().viewport.cells.any { it.formatted == "31415" })
        vm.turnPage(1, 0)
        assertEquals("31415", state().viewport.cellAt(19, 49)!!.formatted)

        // A pivot that leaves fewer rows than this page starts at shows the first page.
        val month = state().columnCategories.first { it.name == "Month" }
        vm.applyPivotLayout(month.id, "")
        assertEquals(0, state().firstRow)
        assertTrue(state().viewport.cells.isNotEmpty())
    }

    @Test
    fun everyFetchedCellOfALargeGridCanBeSelected() {
        val vm = largeGrid()
        vm.selectCell(99, 49)
        val state = vm.uiState.value
        assertEquals(99 to 49, state.selectedRow to state.selectedCol)
        assertEquals(state.viewport.cellAt(99, 49)!!.formatted, state.selectedCellFormatted)
        assertTrue(state.selectedCellFormatted.isNotBlank())
    }
}
