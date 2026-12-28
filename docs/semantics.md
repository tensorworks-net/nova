# Semantic search and linked records

A shared property tells Nova what a field means across collections.
For example, a survey archive calls a field *Surveyor* and a library calls
it *Author*. If both use `dct:creator` and identify the team as
`urn:team:delta`, searching **All files** for `dct:creator=urn:team:delta`
finds both the scan and the team's report.

## Describe a record

Select an entry to see **Property** and **Value** in the Metadata tab.
A reference to an entry Nova has in its library shows the name of that entry,
such as an artist. **Copy URL** in its menu copies the full `nova:` address.
Hover over a property to see its full identifier. Right-click to copy the
value or find matching entries, including ones in other indexes that use
a different display name for the same property. Double-click a Nova URL in
the Metadata tab or choose **Open Nova link** from its menu.

In your own index, choose **Edit metadata** or add a file or folder. Pick
a property such as **Title** or **Genre** and enter a value. Nova suggests
the type and creates the field when you save a value. You can also enter
a property IRI or a plain local field. A folder has one record. A listed
index has a record in its parent, separate from the publisher's description.

In **Index details** you can do the following.

- **Vocabulary** lets you add or edit properties. Leave **Display name**
  blank to derive it automatically. For example, `dct:isPartOf` appears
  as *Is Part Of*. You can call `dct:creator` *Artist* in a music collection
  and *Author* in a library. Both respond to the same `dct:creator` query.
  Changing a display name keeps the stored field and search key intact.
  When adding a property, you can explicitly bind an existing local field.
  Choose **Import** to copy the vocabulary of a public index in your library.
  Later edits to the source do not change the copy.
- **Metadata** sets the field types. A **Reference** is an absolute
  identifier such as `https://example.org/people/Ada`. Copy a Nova identifier
  from **Related** to link to a published entry.
- **Index properties** describes the index itself. Try `dct:description`
  with Text or `dct:license` with Reference.
- **Query graph** runs SPARQL queries against local signed snapshots.
  Choose **Run query** to see the results on the same page. **Copy results**
  copies the full output as JSON. **Export JSON-LD** exports the index's
  published graph. Use complete metadata for graph queries. An export is
  readable plaintext even for an encrypted index.

In the **Metadata** tab, right-click a property to copy its displayed value or
choose one of two JSON-LD options. **Copy semantic relationship** includes
the entry identifier, the full property IRI and all values of that property.
For a nested field, this copies the containing top-level property.
**Copy full metadata** includes the selected entry’s types, label, index,
content identifier when available, and all metadata including outgoing links.
Both commands use expanded JSON-LD and preserve reference addresses and
data types. They include local edits. They do not copy other entries or
backlinks from other indexes.

In **Related**, **This entry** shows the file and its index. Each outgoing
link shows the publisher’s label, such as **Recorded by**, alongside its
destination. **Referenced by** shows which other entry links here and
what that publisher calls the relationship. Nova shows up to 100 backlinks
from complete local indexes. It resolves names, version labels and removal
notices locally.

Right-click a link to copy its displayed value, its original URL or its
semantic relationship. **Copy semantic relationship** copies just that
link as expanded JSON-LD. A backlink keeps the other entry as the subject.
**Copy full metadata** copies the selected entry, even on a backlink.
Double-click a Nova link to open it. Nova never retrieves an external
context or automatically follows a reference.

## Search across publishers

Open **Advanced search** next to the search box. Enter keywords or a query in
**Keywords**, or leave it blank to search by filters alone. In the table,
start typing in a **Field** cell to see suggestions from your library or the
open index. On Windows and Linux, you can also type part of a field key such
as `dct:cr` and press **Enter** to choose **Creator**. Use the arrow keys to
change the selection or **Esc** to dismiss the list. Nova offers conditions
and values for the chosen field. Use **Add filter** for more rows.

All filters must match. For example, use two **Size** rows with **at least**
and **at most** to search within a range. Nova ignores rows with blank values.
Choose **Search** to put the query in the search box. You can edit it there
or reopen **Advanced search** to adjust the rows.

You can also type a query. In **All files**, try `schema:genre=ambient`, `rdf:type=schema:Book` or
`dct:issued>=2025-01-01`. A full property IRI goes in angle brackets, as in
`<http://purl.org/dc/terms/title>="Blue Sky"`. Local names still work.
`title:blue` finds values that start with the text, `title:*blue` those that
contain it. Quote text with spaces, as in `title:*"blue sky"`. A day such as
`added_at=2025-01-01` covers the whole day.
Reference equality is exact, including case. Text searches ignore case.
Peer searches use each index's local field names.

## Trace a scan through two reports

In the [Mill Bend example](https://tensorworks.net/labs/nova), a survey team
discovers an error in a scan. To find the evacuation plans that depend on
it, the county uses three indexes.

| Index | Property | Value |
| --- | --- | --- |
| River Surveys | `dct:identifier` | The text `K17.rgb` on the scan |
| County Library | `dct:source` | A reference to the scan on each of two reports |
| Evacuation Plans | `dct:references` | A reference to each report a plan cites |

Publish the scan first. Use **Copy URL** on its entry and paste that URL
as a **Reference** on each report. Publish the reports, then use their
entry URLs on the plans and publish the plans. You can now open **Related**
on the scan and follow the incoming links to each report and its plans.

With complete local metadata for all three indexes, open **Index details >
Query graph**. Select **Include all readable indexes**, paste the query and
choose **Run query**. This scope includes readable private indexes.

```sparql
SELECT DISTINCT ?plan WHERE {
  ?scan dct:identifier "K17.rgb" .
  ?report dct:source ?scan .
  ?plan dct:references ?report .
}
```

The query returns three plan URLs. North Ridge cites the flood report,
Old Ferry cites the levee report, and East Bank cites both. `DISTINCT`
returns East Bank once. None of the plans has to mention `K17.rgb`.

## Command line

For this example, replace `INDEX` with the local ID of a new index, `main`
with your signing key's name and `book.pdf` with a file you can publish.
Direct property keys such as
`--fields '{"dct:title":"Blue Sky","schema:genre":"Novel"}'` create or
reuse mappings. A property in `--semantics` can include an optional
`"label":"Author"` alongside `"iri":"dct:creator"`.

An inline JSON-LD context can provide the
field definitions. Nova accepts absolute prefix definitions, aliases and
term definitions with `@id` and optional `@type`. The built-in prefixes are
`dct`, `schema`, `rdf`, `rdfs`, `xsd`, `skos` and `sh`.

```sh
nova-cli configure INDEX --semantics '{"class":"schema:Book","about":{"dct:description":"My library"}}' --context '{"title":"dct:title","author":{"@id":"dct:creator","@type":"@id"}}'
nova-cli add INDEX book.pdf --fields '{"title":"Blue Sky","author":"https://example.org/people/Ada"}'
nova-cli publish INDEX main
nova-cli search 'dct:creator=https://example.org/people/Ada'
nova-cli related INDEX 1
nova-cli context INDEX
nova-cli shapes INDEX
nova-cli jsonld INDEX > books.jsonld
nova-cli sparql 'SELECT ?g ?book WHERE { GRAPH ?g { ?book a schema:Book } }'
```

`configure INDEX --vocabulary SOURCE` imports a published vocabulary.
For explicit constraints use `--schema '{"writer":"reference"}'` with
`--semantics '{"properties":{"writer":{"iri":"dct:creator","required":true,"single":true}}}'`.
The optional `allowed` array contains permitted strings or identifiers.
`shapes` expresses these constraints as SHACL Core in JSON-LD.

SPARQL builds an in-memory dataset on demand from the latest available
signed snapshots. Each version is a named graph, and the default graph
combines them. Use `--index INDEX` to scope the data and memory used.
A query without a scope includes readable private indexes. For a taxonomy
try `SELECT ?child ?ancestor WHERE { ?child skos:broader+ ?ancestor }`.

[All guides](README.md)
