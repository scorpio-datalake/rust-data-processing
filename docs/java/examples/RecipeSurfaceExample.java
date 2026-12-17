import io.github.scorpio_datalake.rust_data_processing.ffi.RdpNativeJson;
import io.github.scorpio_datalake.rust_data_processing.fixture.PipelineJsonFixtures;
import io.github.scorpio_datalake.rust_data_processing.scenario.PytestMirrorAssertions;
import java.lang.foreign.Arena;
import java.lang.foreign.Linker;
import java.lang.foreign.SymbolLookup;
import java.nio.file.Path;
import org.json.JSONArray;
import org.json.JSONObject;

/**
 * Date parse, dedupe, comparisons, and a CSV whose header is not row 0.
 *
 * <p>Payloads live under {@code tests/fixtures/recipe_surface/}. Date parse and comparisons return
 * {@code matched} plus {@code held_aside}. Dedupe drops duplicate keys. Header and footer options
 * go through {@code rdp_ingest_csv_path}.
 */
public final class RecipeSurfaceExample {

  private static final String BUNDLE = "recipe_surface";

  private RecipeSurfaceExample() {}

  public static JSONObject demonstrate(
      Linker linker, SymbolLookup lookup, Arena arena, Path fixturesDir) throws Throwable {
    Path bundle =
        PipelineJsonFixtures.resolveBundleRoot(fixturesDir, BUNDLE)
            .orElseThrow(() -> new IllegalStateException("tests/fixtures/" + BUNDLE + " missing"));

    JSONObject parsed =
        recipe(linker, lookup, arena, PipelineJsonFixtures.readUtf8(bundle, "parse_date.payload.json"));
    JSONArray matchedDays = parsed.getJSONObject("matched").getJSONArray("rows");
    JSONArray heldDays = parsed.getJSONObject("held_aside").getJSONArray("rows");
    if (matchedDays.length() != 2 || heldDays.length() != 2) {
      throw new IllegalStateException("parse_date expected 2 matched and 2 held rows");
    }
    if (!matchedDays.getJSONArray(0).getJSONObject(2).has("Date")) {
      throw new IllegalStateException("parsed day is not a Date");
    }
    if (!"not-a-date".equals(heldDays.getJSONArray(0).getJSONObject(2).getString("Utf8"))) {
      throw new IllegalStateException("unparsed day was rewritten");
    }

    JSONObject deduped =
        recipe(linker, lookup, arena, PipelineJsonFixtures.readUtf8(bundle, "dedupe.payload.json"));
    JSONArray kept = deduped.getJSONObject("matched").getJSONArray("rows");
    if (kept.length() != 2
        || !"Ada".equals(kept.getJSONArray(0).getJSONObject(1).getString("Utf8"))
        || !"Lin".equals(kept.getJSONArray(1).getJSONObject(1).getString("Utf8"))) {
      throw new IllegalStateException("dedupe keep=first did not keep Ada and Lin");
    }

    JSONObject compared =
        recipe(
            linker, lookup, arena, PipelineJsonFixtures.readUtf8(bundle, "split_filter.payload.json"));
    JSONArray gt = compared.getJSONObject("matched").getJSONArray("rows");
    JSONArray heldIds = compared.getJSONObject("held_aside").getJSONArray("rows");
    if (gt.length() != 2 || gt.getJSONArray(0).getJSONObject(0).getLong("Int64") != 2) {
      throw new IllegalStateException("split_filter gt did not keep id > 1");
    }
    if (heldIds.length() != 2 || heldIds.getJSONArray(0).getJSONObject(0).getLong("Int64") != 1) {
      throw new IllegalStateException("split_filter did not hold id 1 aside");
    }

    Path csv = fixturesDir.resolve(BUNDLE).resolve("layout.csv").toAbsolutePath().normalize();
    String schema = PipelineJsonFixtures.loadSchemaJson(bundle, "schemas/layout.schema.json");
    String options = PipelineJsonFixtures.readUtf8(bundle, "payloads/layout.options.json");
    JSONObject ingested =
        RdpNativeJson.invokeIngestCsvPath(linker, lookup, arena, csv.toString(), schema, options);
    PytestMirrorAssertions.assertEnvelopeOk(ingested);
    JSONArray rows =
        ingested.getJSONObject("interchange").getJSONObject("dataset").getJSONArray("rows");
    if (rows.length() != 2
        || !"Ada".equals(rows.getJSONArray(0).getJSONObject(1).getString("Utf8"))
        || !"Grace".equals(rows.getJSONArray(1).getJSONObject(1).getString("Utf8"))) {
      throw new IllegalStateException("header_row_index / skip_footer_rows did not yield Ada and Grace");
    }
    return parsed;
  }

  private static JSONObject recipe(Linker linker, SymbolLookup lookup, Arena arena, String payload)
      throws Throwable {
    JSONObject root = RdpNativeJson.recipeOps(linker, lookup, arena, payload);
    PytestMirrorAssertions.assertEnvelopeOk(root);
    return root.getJSONObject("interchange");
  }

  public static void main(String[] args) throws Throwable {
    Path lib = RdpNativeJson.resolveNativeLibraryFromEnvOrProperty();
    if (lib == null) {
      System.err.println("Set RDP_JVM_SYS or -Drdp.jvm.sys.library");
      System.exit(2);
    }
    Linker linker = Linker.nativeLinker();
    try (Arena arena = Arena.ofConfined()) {
      SymbolLookup lookup = SymbolLookup.libraryLookup(lib, arena);
      RdpNativeJson.invokeAbiVersion(linker, lookup);
      Path fixtures =
          PipelineJsonFixtures.resolveTestsFixturesDir()
              .orElseThrow(() -> new IllegalStateException("tests/fixtures not found"));
      demonstrate(linker, lookup, arena, fixtures);
      System.out.println("recipe surface: parse_date, dedupe, split_filter, header/footer ingest");
    }
  }
}
