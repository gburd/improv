package llc.improv.app.ui

import androidx.lifecycle.ViewModel
import llc.improv.app.workbook.ModelStore
import llc.improv.app.workbook.WorkbookEntry
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import uniffi.improv_android_ffi.AxisOrientation
import uniffi.improv_android_ffi.CategoryTile
import uniffi.improv_android_ffi.FormulaEntry
import uniffi.improv_android_ffi.ImprovMobileEngine
import uniffi.improv_android_ffi.MeasureSummary
import uniffi.improv_android_ffi.SliceAnalyticsSummary
import uniffi.improv_android_ffi.ViewportCell
import uniffi.improv_android_ffi.ViewportSnapshot

/** The most rows and columns the grid shows at once; the rest are on further pages. */
const val PAGE_ROWS = 100
const val PAGE_COLS = 50

/**
 * The spreadsheet UI state for the currently open workbook.  Every field
 * defaults to a neutral empty value; real content is seeded from the opened
 * model in [ImprovViewModel.refreshFromEngine].  Nothing here is tied to a
 * particular demo model.
 */
data class ImprovUiState(
    val activeModelId: String? = null,
    val activeViewName: String = "",
    val rowCategories: List<CategoryTile> = emptyList(),
    val columnCategories: List<CategoryTile> = emptyList(),
    val pageCategories: List<CategoryTile> = emptyList(),
    val measures: List<MeasureSummary> = emptyList(),
    val formulas: List<FormulaEntry> = emptyList(),
    val viewport: ViewportSnapshot = ViewportSnapshot(
        rowHeaders = emptyList(),
        colHeaders = emptyList(),
        totalRows = 0u,
        totalCols = 0u,
        activeMeasureId = "",
        activeMeasureName = "",
        cells = emptyList(),
    ),
    /** Where in the whole grid [viewport] starts. */
    val firstRow: Int = 0,
    val firstCol: Int = 0,
    /** The selected cell, counted from the start of [viewport]. */
    val selectedRow: Int = 0,
    val selectedCol: Int = 0,
    val selectedCellCoordinate: String = "",
    val selectedCellFormatted: String = "",
    val selectedCellEditBuffer: String = "",
    val selectedCellIsDerived: Boolean = false,
    val scrollRowIndex: Int = 0,
    val scrollColIndex: Int = 0,
    val formulaInput: String = "",
    val autocompleteSuggestions: List<String> = emptyList(),
    val formulaError: String? = null,
    val activeAnalyticsMeasure: String = "",
    val sliceAnalytics: SliceAnalyticsSummary = SliceAnalyticsSummary(
        measureName = "",
        cellCount = 0u,
        sum = 0.0,
        mean = 0.0,
        median = 0.0,
        min = 0.0,
        max = 0.0,
        stdDev = 0.0,
        seriesLabels = emptyList(),
        seriesValues = emptyList(),
    ),
    val csvImportExportBuffer: String = "",
    val statusMessage: String = "",
)

/** The workbook library state: what the home screen lists when no model is open. */
data class LibraryUiState(
    val workbooks: List<WorkbookEntry> = emptyList(),
    val errorMessage: String? = null,
)

/**
 * Owns the workbook library and the single live engine for the open model.
 *
 * The ViewModel no longer takes one engine for life.  It holds a [ModelStore]
 * and an engine factory, opens an engine when the user opens a workbook, and
 * closes it when they return to the library, so one process can move between
 * many `.db` stores.  Both the store and the factory are injected, which keeps
 * the model-switching and seeding logic unit-testable: a test passes a
 * temp-dir [ModelStore] and the real [ImprovMobileEngine.openOrCreate] factory.
 */
class ImprovViewModel(
    private val modelStore: ModelStore,
    private val engineFactory: (String) -> ImprovMobileEngine = { ImprovMobileEngine.openOrCreate(it) },
) : ViewModel() {

    // Null until the user opens or creates a workbook.  Every engine-touching
    // method guards on this so a no-model library state cannot call the FFI.
    private var engine: ImprovMobileEngine? = null

    private val _uiState = MutableStateFlow(ImprovUiState())
    val uiState: StateFlow<ImprovUiState> = _uiState.asStateFlow()

    private val _libraryState = MutableStateFlow(LibraryUiState())
    val libraryState: StateFlow<LibraryUiState> = _libraryState.asStateFlow()

    init {
        refreshLibrary()
    }

    // ---- Workbook library / lifecycle --------------------------------------

    /** Re-reads the workbook directory into [libraryState]. */
    fun refreshLibrary() {
        _libraryState.update {
            try {
                it.copy(workbooks = modelStore.list(), errorMessage = null)
            } catch (e: Exception) {
                it.copy(errorMessage = e.message ?: "Could not list workbooks")
            }
        }
    }

    /** True when a workbook is open and the spreadsheet surface should show. */
    fun hasOpenModel(): Boolean = _uiState.value.activeModelId != null

    /**
     * Opens the workbook [id], switching the live engine to its `.db` store and
     * seeding the UI state from the model.  Safe to call for the already-open id
     * (it simply refreshes).  A workbook that cannot be read is left as it is
     * and the library says why.
     */
    fun openModel(id: String) {
        val normalized = id.trim()
        if (normalized.isEmpty()) return
        try {
            closeEngine()
            engine = engineFactory(modelStore.dbPathFor(normalized))
            _uiState.value = ImprovUiState(activeModelId = normalized)
            val name = _libraryState.value.workbooks.firstOrNull { it.id == normalized }?.displayName
                ?: normalized
            refreshFromEngine(selectedRow = 0, selectedCol = 0, status = "Opened '$name'")
            syncSummaryToStore(normalized, name)
        } catch (e: Exception) {
            returnToLibrary("Could not open '$normalized': ${e.message}")
        }
    }

    /** Closes whatever is open and shows [error] on the library screen. */
    private fun returnToLibrary(error: String) {
        close()
        _libraryState.update { it.copy(errorMessage = error) }
    }

    /**
     * Allocates a workbook for [displayName], opens an engine on it, and fills it
     * with [seed].  When any step fails the half-made workbook is removed, so
     * the library never lists one that was not created.
     */
    private fun createWorkbook(
        displayName: String,
        summary: String,
        status: String,
        seed: (ImprovMobileEngine) -> Unit,
    ) {
        var id: String? = null
        try {
            id = modelStore.create(displayName, summary)
            closeEngine()
            val created = engineFactory(modelStore.dbPathFor(id))
            engine = created
            seed(created)
            _uiState.value = ImprovUiState(activeModelId = id)
            refreshFromEngine(selectedRow = 0, selectedCol = 0, status = status)
            syncSummaryToStore(id, displayName)
            refreshLibrary()
        } catch (e: Exception) {
            closeEngine()
            id?.let { modelStore.delete(it) }
            returnToLibrary("Could not create '$displayName': ${e.message}")
        }
    }

    /**
     * Creates a blank-starter workbook named [displayName] and opens it.  The
     * engine's open_or_create auto-seeds the sample model into a new `.db`, so
     * createBlankModel() is called immediately after to overwrite it with the
     * Period x Department starter.
     */
    fun createBlankWorkbook(displayName: String) {
        val name = displayName.trim().ifEmpty { "Untitled Workbook" }
        createWorkbook(name, "New workbook", "Created '$name'") { it.createBlankModel() }
    }

    /**
     * Creates an example workbook named [displayName] and opens it.  The
     * auto-seed on a fresh `.db` already IS the sample, so the engine opens
     * directly onto it.
     */
    fun createSampleWorkbook(displayName: String) {
        val name = displayName.trim().ifEmpty { "Sample Workbook" }
        // Force the canonical sample even if the db existed from a prior id reuse.
        createWorkbook(name, "Example model", "Created example '$name'") { it.loadSampleModel() }
    }

    /** Renames the given workbook's display name and refreshes the library. */
    fun renameWorkbook(id: String, newName: String) {
        try {
            modelStore.rename(id, newName)
            if (_uiState.value.activeModelId == id) {
                _uiState.update { it.copy(activeViewName = newName.trim()) }
            }
            refreshLibrary()
        } catch (e: Exception) {
            _libraryState.update { it.copy(errorMessage = e.message ?: "Could not rename workbook") }
        }
    }

    /** Deletes the given workbook; closes it first when it is the open one. */
    fun deleteWorkbook(id: String) {
        if (_uiState.value.activeModelId == id) {
            close()
        }
        modelStore.delete(id)
        refreshLibrary()
    }

    /** Closes the open workbook and returns to the library. */
    fun closeModel() {
        if (enterTypedValue()) close()
    }

    private fun close() {
        val unsaved = closeEngine()
        _uiState.value = ImprovUiState()
        refreshLibrary()
        if (unsaved != null) {
            _libraryState.update { it.copy(errorMessage = "The last changes are lost: $unsaved") }
        }
    }

    /**
     * Closes the engine after one more try at what an earlier save could not
     * store.  Returns why that failed, or null when everything is stored.
     */
    private fun closeEngine(): String? {
        val closing = engine ?: return null
        engine = null
        return closing.use {
            try {
                it.saveUnsaved()
                null
            } catch (e: Exception) {
                e.message
            }
        }
    }

    /** Writes the opened model's category x measure shape back to the sidecar. */
    private fun syncSummaryToStore(id: String, displayName: String) {
        val e = engine ?: return
        try {
            val cats = e.getCategories().size
            val meas = e.getMeasures().size
            modelStore.updateSummary(id, displayName, "$cats categories × $meas measures")
        } catch (_: Exception) {
            // A summary refresh is best-effort; a failure must not block opening.
        }
    }

    /** Re-syncs the open model's summary, resolving its name from the sidecar. */
    private fun syncOpenModelSummary() {
        val id = _uiState.value.activeModelId ?: return
        val name = modelStore.list().firstOrNull { it.id == id }?.displayName ?: id
        syncSummaryToStore(id, name)
    }

    // ---- Model editing (guarded on an open engine) -------------------------

    /**
     * Enters the value typed for the selected cell, if it is not entered yet, so
     * that going on to something else does not drop it.  Returns false, with the
     * reason as the status, when that failed; the editor then shows the cell's
     * own value again, so that going on a second time works.
     */
    private fun enterTypedValue(): Boolean {
        val engine = engine ?: return true
        val state = _uiState.value
        if (state.selectedCellEditBuffer == editText(state.selectedCellFormatted)) return true
        val typed = state.selectedCellEditBuffer.trim()
        val number = typed.toDoubleOrNull()
        val problem = when {
            state.selectedCellIsDerived ->
                "Derived cells are computed by formulas; edit the formula instead."
            number == null -> "'$typed' is not a number; the cell is unchanged"
            else -> try {
                val row = state.firstRow + state.selectedRow
                val col = state.firstCol + state.selectedCol
                engine.setCellValue(row.toUInt(), col.toUInt(), number)
                null
            } catch (e: Exception) {
                "Edit error: ${e.message}"
            }
        }
        refreshFromEngine(status = problem ?: "Updated ${state.selectedCellCoordinate} = $number")
        return problem == null
    }

    /** What the cell editor starts from for a cell that shows [formatted]. */
    private fun editText(formatted: String): String = formatted.replace(",", "")

    /**
     * Runs [action] on the open engine, after entering a typed value.  When it
     * fails, the grid is read again all the same: a change that could not be
     * saved is still in the model.
     */
    private fun change(what: String, action: (ImprovMobileEngine) -> Unit) {
        val engine = engine ?: return
        if (!enterTypedValue()) return
        try {
            action(engine)
        } catch (e: Exception) {
            refreshFromEngine(status = "$what error: ${e.message}")
        }
    }

    fun refreshFromEngine(
        selectedRow: Int = _uiState.value.selectedRow,
        selectedCol: Int = _uiState.value.selectedCol,
        status: String? = null,
        firstRow: Int = _uiState.value.firstRow,
        firstCol: Int = _uiState.value.firstCol,
        modelChanged: Boolean = true,
    ) {
        val engine = engine ?: return
        val allCategories = engine.getCategories()
        val rowCats = allCategories
            .filter { it.orientation == AxisOrientation.ROW }
            .sortedBy { it.positionIndex }
        val colCats = allCategories
            .filter { it.orientation == AxisOrientation.COLUMN }
            .sortedBy { it.positionIndex }
        val pageCats = allCategories
            .filter { it.orientation == AxisOrientation.PAGE }
            .sortedBy { it.positionIndex }

        val measures = engine.getMeasures()
        val formulas = engine.getFormulas()
        val vp = engine.getViewport(firstRow.toUInt(), PAGE_ROWS.toUInt(), firstCol.toUInt(), PAGE_COLS.toUInt())
        if (vp.cells.isEmpty() && (firstRow > 0 || firstCol > 0)) {
            // The grid shrank, as by a pivot, and no longer reaches this page.
            return refreshFromEngine(0, 0, status, firstRow = 0, firstCol = 0)
        }

        val rows = vp.rowHeaders.size
        val cols = vp.colHeaders.size
        val clampedRow = if (rows > 0) selectedRow.coerceIn(0, rows - 1) else 0
        val clampedCol = if (cols > 0) selectedCol.coerceIn(0, cols - 1) else 0

        val selectedCell = vp.cellAt(clampedRow, clampedCol)
        val semanticCoord = buildSemanticCoordinate(
            rowCats = rowCats,
            colCats = colCats,
            pageCats = pageCats,
            viewport = vp,
            row = clampedRow,
            col = clampedCol,
            cell = selectedCell,
        )

        val current = _uiState.value
        val suggestions = engine.autocompleteFormula(current.formulaInput)
        // Analytics defaults to the selected cell's measure, else the previously
        // chosen measure if it still exists, else the model's last measure.
        val targetAnalyticsMeasure = selectedCell?.measureName?.takeIf { it.isNotBlank() }
            ?: current.activeAnalyticsMeasure.takeIf { name ->
                name.isNotBlank() && measures.any { it.name.equals(name, ignoreCase = true) }
            }
            ?: measures.lastOrNull()?.name
        // The statistics read every cell of the slice, so a move of the selection
        // within one measure keeps them.
        val analyticsSummary = if (!modelChanged && targetAnalyticsMeasure == current.sliceAnalytics.measureName) {
            current.sliceAnalytics
        } else {
            targetAnalyticsMeasure?.let { engine.getSliceAnalytics(it) }
        }

        // The view name and formula hint derive from the model's real shape, not
        // a demo literal, and only fill in while they are still empty.
        val derivedViewName = current.activeViewName.ifBlank { deriveViewName(rowCats, colCats) }
        val derivedFormulaInput = current.formulaInput.ifBlank { deriveFormulaHint(measures) }

        _uiState.update {
            it.copy(
                activeViewName = derivedViewName,
                rowCategories = rowCats,
                columnCategories = colCats,
                pageCategories = pageCats,
                measures = measures,
                formulas = formulas,
                viewport = vp,
                firstRow = firstRow,
                firstCol = firstCol,
                selectedRow = clampedRow,
                selectedCol = clampedCol,
                selectedCellCoordinate = semanticCoord,
                selectedCellFormatted = selectedCell?.formatted.orEmpty(),
                selectedCellEditBuffer = editText(selectedCell?.formatted.orEmpty()),
                selectedCellIsDerived = selectedCell?.isDerived ?: false,
                formulaInput = derivedFormulaInput,
                autocompleteSuggestions = suggestions,
                activeAnalyticsMeasure = analyticsSummary?.measureName.orEmpty(),
                sliceAnalytics = analyticsSummary ?: it.sliceAnalytics,
                statusMessage = status ?: it.statusMessage,
            )
        }
    }

    /** "Time × Product" style name from the first row/column categories, or a neutral label. */
    private fun deriveViewName(rowCats: List<CategoryTile>, colCats: List<CategoryTile>): String {
        val rowName = rowCats.firstOrNull()?.name
        val colName = colCats.firstOrNull()?.name
        return when {
            rowName != null && colName != null -> "$rowName × $colName"
            rowName != null -> rowName
            colName != null -> colName
            else -> "Workbook"
        }
    }

    /** A starter formula hint from the model's last computed measure, or empty when it has none. */
    private fun deriveFormulaHint(measures: List<MeasureSummary>): String {
        val name = measures.lastOrNull { it.isDerived }?.name ?: return ""
        return "$name = "
    }

    private fun buildSemanticCoordinate(
        rowCats: List<CategoryTile>,
        colCats: List<CategoryTile>,
        pageCats: List<CategoryTile>,
        viewport: ViewportSnapshot,
        row: Int,
        col: Int,
        cell: ViewportCell?,
    ): String {
        val parts = mutableListOf<String>()
        val rowHeader = viewport.rowHeaders.getOrNull(row).orEmpty()
        val colHeader = viewport.colHeaders.getOrNull(col).orEmpty()

        val rowCategoryLabel = rowHeader.substringBefore(" · ").trim()
        val rowCatValues = rowCategoryLabel.split(" / ")
        rowCats.forEachIndexed { idx, tile ->
            val v = rowCatValues.getOrNull(idx)?.takeIf { it.isNotBlank() }
                ?: tile.items.firstOrNull()?.name
                ?: "*"
            parts.add("${tile.name}:$v")
        }

        val colCatValues = colHeader.split(" / ")
        colCats.forEachIndexed { idx, tile ->
            val v = colCatValues.getOrNull(idx)?.takeIf { it.isNotBlank() }
                ?: tile.items.firstOrNull()?.name
                ?: "*"
            parts.add("${tile.name}:$v")
        }

        pageCats.forEach { tile ->
            val selectedName = tile.items
                .firstOrNull { it.id == tile.selectedPageItemId }
                ?.name
                ?: tile.items.firstOrNull()?.name
                ?: "*"
            parts.add("${tile.name}:$selectedName")
        }

        val measureName = cell?.measureName?.takeIf { it.isNotBlank() }
            ?: rowHeader.substringAfter(" · ", missingDelimiterValue = "Value")
        parts.add("Measure:$measureName")

        return parts.joinToString("|")
    }

    fun selectCell(row: Int, col: Int) {
        if (!enterTypedValue()) return
        refreshFromEngine(selectedRow = row, selectedCol = col, modelChanged = false)
    }

    /** Shows the page of the grid [rowPages] down and [colPages] to the right, if there is one. */
    fun turnPage(rowPages: Int, colPages: Int) {
        val state = _uiState.value
        val firstRow = state.firstRow + rowPages * PAGE_ROWS
        val firstCol = state.firstCol + colPages * PAGE_COLS
        if (firstRow !in 0 until state.viewport.totalRows.toInt()) return
        if (firstCol !in 0 until state.viewport.totalCols.toInt()) return
        if (!enterTypedValue()) return
        refreshFromEngine(selectedRow = 0, selectedCol = 0, firstRow = firstRow, firstCol = firstCol)
        updateScrollIndices(0, 0)
    }

    fun moveCellFocus(deltaRow: Int, deltaCol: Int) {
        val state = _uiState.value
        val maxRow = (state.viewport.rowHeaders.size - 1).coerceAtLeast(0)
        val maxCol = (state.viewport.colHeaders.size - 1).coerceAtLeast(0)
        val nextRow = (state.selectedRow + deltaRow).coerceIn(0, maxRow)
        val nextCol = (state.selectedCol + deltaCol).coerceIn(0, maxCol)
        selectCell(nextRow, nextCol)
    }

    fun moveTabFocus(reverse: Boolean = false) {
        val state = _uiState.value
        val rows = state.viewport.rowHeaders.size.coerceAtLeast(1)
        val cols = state.viewport.colHeaders.size.coerceAtLeast(1)
        val flat = state.selectedRow * cols + state.selectedCol
        val nextFlat = if (reverse) {
            (flat - 1 + rows * cols) % (rows * cols)
        } else {
            (flat + 1) % (rows * cols)
        }
        selectCell(nextFlat / cols, nextFlat % cols)
    }

    fun updateScrollIndices(rowIndex: Int, colIndex: Int) {
        _uiState.update {
            it.copy(scrollRowIndex = rowIndex, scrollColIndex = colIndex)
        }
    }

    fun pivotCategory(
        categoryId: String,
        targetAxis: AxisOrientation,
        newIndex: Int = 0,
    ) {
        change("Pivot") { engine ->
            engine.pivotCategory(categoryId, targetAxis, newIndex.coerceAtLeast(0).toUInt())
            val catName = (_uiState.value.rowCategories + _uiState.value.columnCategories + _uiState.value.pageCategories)
                .firstOrNull { it.id == categoryId || it.name.equals(categoryId, ignoreCase = true) }
                ?.name ?: categoryId
            refreshFromEngine(status = "Pivoted '$catName' to ${targetAxis.name} axis")
        }
    }

    fun cycleCategoryAxis(tile: CategoryTile) {
        val nextAxis = when (tile.orientation) {
            AxisOrientation.ROW -> AxisOrientation.COLUMN
            AxisOrientation.COLUMN -> AxisOrientation.PAGE
            AxisOrientation.PAGE -> AxisOrientation.ROW
        }
        pivotCategory(tile.id, nextAxis, 0)
    }

    fun selectPageItem(categoryId: String, itemId: String) {
        change("Page") { engine ->
            engine.selectPageItem(categoryId, itemId)
            refreshFromEngine(status = "Updated page slice filter")
        }
    }

    fun addCategory(name: String, itemsCsv: String, orientation: AxisOrientation) {
        val engine = engine ?: return
        if (!enterTypedValue()) return
        val trimmed = name.trim()
        if (trimmed.isEmpty()) {
            _uiState.update { it.copy(formulaError = "Category name is required") }
            return
        }
        val items = itemsCsv
            .split(",")
            .map { it.trim() }
            .filter { it.isNotEmpty() }
        try {
            val tile = engine.addCategory(trimmed, items, orientation)
            _uiState.update { it.copy(formulaError = null) }
            refreshFromEngine(status = "Added category '${tile.name}' (${tile.items.size} items) on ${orientation.name}")
            syncOpenModelSummary()
        } catch (e: Exception) {
            refreshFromEngine()
            _uiState.update { it.copy(formulaError = e.message ?: "Failed to add category") }
        }
    }

    fun onFormulaInputChanged(text: String) {
        val suggestions = engine?.autocompleteFormula(text) ?: emptyList()
        _uiState.update {
            it.copy(
                formulaInput = text,
                autocompleteSuggestions = suggestions,
                formulaError = null,
            )
        }
    }

    fun applyAutocompleteChip(suggestion: String) {
        val current = _uiState.value.formulaInput
        val next = if (current.isBlank()) {
            suggestion
        } else if (current.endsWith(" ") || current.endsWith("(") || current.endsWith("=")) {
            "$current$suggestion"
        } else {
            val lastSpace = current.lastIndexOfAny(charArrayOf(' ', '(', '='))
            if (lastSpace >= 0) {
                current.substring(0, lastSpace + 1) + suggestion
            } else {
                "$current $suggestion"
            }
        }
        onFormulaInputChanged("$next ")
    }

    fun submitFormula(expression: String = _uiState.value.formulaInput) {
        val engine = engine ?: return
        if (!enterTypedValue()) return
        try {
            val entry = engine.upsertFormula(expression)
            _uiState.update {
                it.copy(
                    formulaInput = entry.expression,
                    formulaError = null,
                )
            }
            refreshFromEngine(status = "Evaluated formula: ${entry.expression} (${entry.naturalLanguage})")
            syncOpenModelSummary()
        } catch (e: Exception) {
            refreshFromEngine()
            _uiState.update {
                it.copy(
                    formulaError = e.message ?: "Invalid formula",
                    statusMessage = "Formula error: ${e.message}",
                )
            }
        }
    }

    fun onSelectedCellEditBufferChanged(text: String) {
        _uiState.update { it.copy(selectedCellEditBuffer = text) }
    }

    /** Enters the typed value; with none, tries again at what an earlier save could not store. */
    fun commitSelectedCellEdit() = change("Edit") { it.saveUnsaved() }

    /**
     * Rearranges the current categories onto a chosen pivot shape, derived from
     * the model's own categories (never from hardcoded names).  [rowCategoryId]
     * goes to the row axis and [columnCategoryId] to the column axis; every other
     * category falls to the page axis.  When either id is blank the first two
     * categories are used, so a caller can request a plain "swap rows/cols".
     */
    fun applyPivotLayout(rowCategoryId: String, columnCategoryId: String) {
        change("Pivot") { engine ->
            val all = engine.getCategories()
            if (all.isEmpty()) return@change
            val rowId = rowCategoryId.ifBlank { all.getOrNull(0)?.id.orEmpty() }
            val colId = columnCategoryId.ifBlank { all.getOrNull(1)?.id.orEmpty() }
            val rowCat = all.firstOrNull { it.id == rowId }
            val colCat = all.firstOrNull { it.id == colId && it.id != rowId }

            rowCat?.let { engine.pivotCategory(it.id, AxisOrientation.ROW, 0u) }
            colCat?.let { engine.pivotCategory(it.id, AxisOrientation.COLUMN, 0u) }
            all.filter { it.id != rowCat?.id && it.id != colCat?.id }
                .forEach { engine.pivotCategory(it.id, AxisOrientation.PAGE, 0u) }

            val name = deriveViewName(
                listOfNotNull(rowCat),
                listOfNotNull(colCat),
            )
            _uiState.update { it.copy(activeViewName = name) }
            refreshFromEngine(status = "Switched layout to '$name'")
        }
    }

    fun selectAnalyticsMeasure(measureName: String) {
        val engine = engine ?: return
        val summary = engine.getSliceAnalytics(measureName)
        _uiState.update {
            it.copy(
                activeAnalyticsMeasure = summary.measureName,
                sliceAnalytics = summary,
                statusMessage = "Analyzing slice statistics for '${summary.measureName}'",
            )
        }
    }

    fun addCategoryItem(categoryIdOrName: String, itemName: String) {
        val trimmed = itemName.trim()
        if (trimmed.isEmpty()) {
            _uiState.update { it.copy(statusMessage = "Enter a non-empty item name") }
            return
        }
        change("Add item") { engine ->
            val updatedTile = engine.addCategoryItem(categoryIdOrName, trimmed)
            refreshFromEngine(
                status = "Added item '$trimmed' to category '${updatedTile.name}' (${updatedTile.items.size} items)",
            )
        }
    }

    fun addInputMeasure(name: String, defaultValueText: String = "0.0") {
        val trimmed = name.trim()
        if (trimmed.isEmpty()) {
            _uiState.update { it.copy(statusMessage = "Measure name is required") }
            return
        }
        val defaultVal = defaultValueText.trim().toDoubleOrNull() ?: 0.0
        change("Add measure") { engine ->
            val summary = engine.addInputMeasure(trimmed, defaultVal)
            refreshFromEngine(status = "Added input measure '${summary.name}' (default = $defaultVal)")
            syncOpenModelSummary()
        }
    }

    fun deleteMeasure(measureIdOrName: String) {
        change("Delete measure") { engine ->
            engine.deleteMeasure(measureIdOrName)
            refreshFromEngine(selectedRow = 0, selectedCol = 0, status = "Deleted measure '$measureIdOrName'")
            syncOpenModelSummary()
        }
    }

    fun applyWhatIfMultiplier(
        measureName: String,
        multiplier: Double,
        scenarioLabel: String,
    ) {
        change("What-If") { engine ->
            val updatedCells = engine.applyWhatIfMultiplier(measureName, multiplier)
            refreshFromEngine(
                status = "What-If '$scenarioLabel' ($measureName × $multiplier across $updatedCells cells), not saved",
            )
        }
    }

    fun resetWhatIf() {
        val engine = engine ?: return
        try {
            // First, because a covered measure takes a typed value only after it.
            engine.resetWhatIf()
            if (enterTypedValue()) {
                refreshFromEngine(status = "What-If reset: these are the stored values")
            }
        } catch (e: Exception) {
            refreshFromEngine(status = "What-If error: ${e.message}")
        }
    }

    fun onCsvBufferChanged(text: String) {
        _uiState.update { it.copy(csvImportExportBuffer = text) }
    }

    fun exportMeasureToCsvBuffer(measureName: String = _uiState.value.activeAnalyticsMeasure) {
        val engine = engine ?: return
        try {
            val csvText = engine.exportMeasureCsvText(measureName)
            _uiState.update {
                it.copy(
                    csvImportExportBuffer = csvText,
                    statusMessage = "Exported '$measureName' to CSV (${csvText.lines().count { l -> l.isNotBlank() }} rows)",
                )
            }
        } catch (e: Exception) {
            _uiState.update { it.copy(statusMessage = "CSV export error: ${e.message}") }
        }
    }

    fun importCsvFromBuffer(measureNameOverride: String = "") {
        change("CSV import") { engine ->
            val importedCount = engine.importCsvText(_uiState.value.csvImportExportBuffer, measureNameOverride)
            refreshFromEngine(
                status = "Imported $importedCount cells from CSV into multidimensional cube",
            )
            syncOpenModelSummary()
        }
    }

    override fun onCleared() {
        super.onCleared()
        enterTypedValue()
        closeEngine()
    }
}

/** Which of [total] rows or columns ([what]) the grid shows, or null when it shows them all. */
fun pageLabel(what: String, first: Int, shown: Int, total: UInt): String? =
    if (shown.toUInt() == total) null
    else String.format(java.util.Locale.US, "%s %,d to %,d of %,d", what, first + 1, first + shown, total.toInt())

fun ViewportSnapshot.cellAt(row: Int, col: Int): ViewportCell? {
    val cols = colHeaders.size
    if (cols <= 0 || row < 0 || col < 0 || row >= rowHeaders.size || col >= cols) return null
    val idx = row * cols + col
    return cells.getOrNull(idx)
}
