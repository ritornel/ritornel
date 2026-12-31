# Album credits

The merge turns what online sources say about an album's releases into one list of credits: who, in which class of work, and on which of the listener's tracks. It is pure logic in `crates/ritornel-domain/src/credits/`. `crates/ritornel-engine/src/album_credits.rs` turns what a provider returns into the evidence it reads. `arrange`, in the `page` folder there, turns the result into what an album's page shows. A hub fetches what they need by itself and stores it (`apps/server/src/crediting.rs`, `crates/ritornel-catalog/src/credit_store.rs`). `albums.credits` works the page out from that each time it is read (`crates/ritornel-engine/src/credit_page.rs`), and `ritornelctl album credits` prints it. See [`docs/internals/plugins.md`](plugins.md), "Credits", for the providers, and [`docs/internals/identification.md`](identification.md) for how a release is found to be the album.

## How it works

`merge` takes the titles of the listener's tracks, in order, a list of editions, at most one release that is evidence of recordings, and what is verified of the artists in them (`Verified`). A source declares which of the two kinds of release it gives. Each is a `Release`, with an identifier, a track list, the album's artists, and credits. The scheme of the identifier tells one source from another, and what a scheme is called changes nothing.

### Evidence

- **Editions** say what was printed. Each is one vote, on the track list it has.
- **Recordings** say who made them, whatever an edition prints. A reader gives each relationship once, and puts one to a recording, or to a work that is performed, on every track that holds it. The merge relies on that. A release is set aside before anything else when none of its titles is matched to one of the listener's, so it does not say who is who either. Titles are also matched by place in lists of one length (see "Titles"), so an unrelated release with as many titles is not set aside, and its credits count.
- **An edition is its identifier.** Of two copies with one identifier, one is kept. Which one depends on what they say and not on the order that they say it in, nor on the order of the editions. All that they say is compared, also acts without an identifier. What somebody did, which the merge does not go by, decides only between two that are otherwise the same.

### Titles

Editions spell titles differently, so titles are compared in a plain form (`normalise`): letters, digits and `_`, without case, accents, a leading "the", a featured artist, or notes in brackets. A note that names a version is kept apart, so `Relay (Live)` is `relay|live` and never the same as `Relay`. A remix keeps its whole note, because an album may have several.

`match_titles` pairs the listener's titles with those of a list, each title once: first the same titles, then spellings at least 0.8 alike, and then, in lists of one length, titles in the same place. The likeness is Ratcliff and Obershelp's, by shared blocks of characters. It is not the likeness that identification uses, which has lengths to go by as well.

**A title that comes twice is two tracks.** Once titles are paired, `Lines::new` pairs their copies. Where both lists have as many of a title, they go in order: the second `Relay` there is the second here, and a credit on one is not shown on the other. Where one list has more of them, it cannot be told which is which, so a line is every track of its title.

An edition is *compatible* when every title of both lists is paired, and each comes as often in one as in the other.

These are the rules that [ritornel/atlas](https://github.com/ritornel/atlas) publishes for its credits, and a test runs that repository's cases of them (`fixtures/credits/`).

### People

A person is known by a `Key`: their identifier, or the plain form of their own name when the source gives none. A name without a letter or digit as it is written, such as `_` or `&`, names nobody: it joins no keys, and a credit with such a name and no identifier is left out. Two people with one name stay two. `Identities` settles which keys are one person before anything is counted, so the rule treats them as it treats one identifier. It joins keys in three cases:

- **A name within one source of editions.** Editions leave the identifier out of some credits. Such a credit is given to the person of that source who has the name, when exactly one person with an identifier has it. Their own name and the names printed for them count, in every credit that the source's releases give, whatever its class.
- **Identifiers that are verified to be of one artist.** `Verified` says which identifiers an artist has at several services, and whether they are a group. The merge does not ask who says so. Today the server reads it from what MusicBrainz said of an artist when a picture of them was looked for (`verified_in` in `crates/ritornel-engine/src/artist_links.rs`). Nothing is asked for the merge. Only identifiers that the album's releases give are joined, so a link to a profile that the album does not name changes nothing. Neither does a link that would give two artists the same identifier. When an artist has two identifiers at one service, and the album gives both, neither of them is joined, as nothing says which is meant.
- **A person that two sources name.** Sources seldom give each other's identifiers. Two keys are joined when exactly those two have a name, they come from different sources, and at least one is an identifier. Names are the same when their plain form is, so "Ada Quill-Farrow" is "Áda Quíll Farrow", and "A. Quill" is not "Ada Quill". The artists that a release is credited to count as well as the people in its credits. Two identifiers of one service are never joined. The person keeps both keys. Which names are compared goes in two passes (`Names`):
  1. The one that each source prints most for a key. That is the surer sign.
  2. For those who have nobody by that, every name that a source prints for the key, and the person's own name there. A sleeve may have "Quill" throughout for somebody whom Discogs knows as "Ada Quill". The own name is compared and is not counted as printed, so it changes neither which name is printed most nor the one that is shown.

  Verified identifiers are joined after the pairs whose most printed name nobody else has, and before all others. A link may lead to another profile of somebody than the one that an edition credits, so it does not undo a clear pair.

  A third key with the name keeps two apart, with one exception (`is_outvoted`). An odd pressing may be credited to another artist of the name. Such an identifier does not count when another one of the same service is on at least twice as many releases, and no release has both. That is only a majority, so verified identifiers go before it.

  Nobody whom the first pass joined is joined again in the second, by a third source either, and nobody in particular, such as "Traditional", is joined there: a sleeve may have a real name where the source has them. The names of both still count, so one that two others share with them joins nobody.

**A pair that was joined by name holds for its album alone.** It is there so that an album's page shows one person once, and it can be wrong. Nothing may take it for the same person across albums, store it, or go by it from an artist at one service to one at another. Whatever joins people across albums does so by verified identifiers only. `Credited::keys` does not say which way a pair was joined.

### Classes

The studio classes are producer, writer, player, recording and mixing. Any other class is about one edition, such as its mastering or artwork, and so is a class that the merge does not know. Three of these, mastering, artwork and business (`PACKAGE`), are filled like a studio class when there are editions and none is compatible, as when every edition has a bonus track. For each class, `class_credits` works in this order:

1. The compatible editions vote. Whoever at least half of those that fill the class credit is kept.
2. A studio class that names nobody is filled by a vote of every edition, where at least two must agree. Writers from evidence of recordings go before that: when it names any, the class is not filled this way.
3. Whoever the evidence of recordings credits in a studio class is added. For somebody who is there already, it adds tracks (see "Scope").
4. A band may give way to the writers (see below).

Every other class stops after the first step. So where one edition is compatible, no other edition and no recording adds to the mastering, artwork or business, also when that edition names nobody for it. An album without any edition has nobody in these three either. The release at MusicBrainz that an album is matched to is no edition here, though it stands among them for its work on a pressing. Work on a pressing (`pressing`) takes the first step alone and with every edition given, compatible or not: the caller has left it out of the editions that it should not count of (see "On the page").

An *act* is an artist that a release credits the album to by identifier. One with only a name may be somebody else, and takes no part in what follows. Editions often credit a song to the band, where evidence of its recording names the members who wrote it. A *band* is an act that is verified to be a group (`Credited::is_band`). It gives up the titles that those writers cover, unless the evidence of recordings credits it as a writer too, and is left out if it has no title left.

A band is also left out of the writers when others wrote every track that it is credited on, whichever source credits it or them. When its tracks are not known, they must have written the whole album. An act that is one person, or of whom nothing is known, may have written with the others and stays. A band keeps its credits in every other class, such as producer and artwork.

Some artists stand for nobody in particular, such as MusicBrainz's "[traditional]". The reader of a source marks its own (`Contributor::placeholder`). They are credited like anybody, and are marked `placeholder`. They never count as naming somebody, so they do not keep a class from being filled, and a band does not give way to them.

### Scope

A credit is on the whole album (`Scope::Album`) or on tracks (`Scope::Tracks`):

- Editions vote on it. One that credits a person on the whole album has them on each track. When at least half have them on the whole album, that is their scope. Otherwise they are on the tracks that at least half give. So one edition that names a few tracks does not narrow the others.
- When no track has half, the person is kept with no tracks. That is not the whole album, and not the same as no credit.
- A credit on tracks that the source could not make out has no tracks (`Scope::Tracks` of none). The person counts as credited by that edition, and the edition does not vote on the scope. If no other edition does, the person is kept with none.
- A credit on tracks never becomes one on the whole album, even when it is on all of them.
- A person that both kinds of evidence credit in a studio class is on the tracks of either. `Credited::printed` keeps the scope that the editions give, which the page needs for their roles.

Scopes are given as the listener's tracks.

### Names

`same_name` marks people who share a printed name with somebody else whom the album credits in a class that a page shows.

The name to print is the one printed most often, or the first by alphabet of several. Evidence of recordings that credits the person with studio work names them before editions do, and the compatible editions before the others.

A sleeve often prints a short form of a name. Where the source knows the person by an identifier, their own name there is shown in its place (`is_short_for`), in the same order of sources. A short form is the first or the last word of the own name, initials before its last words, such as `A. Quill` for "Ada Quill", or all of its initials in capitals, such as `AQ`. Anything else that is printed is a name that somebody chose, and stays: a stage name, a real name in place of one, or another full name. A name that is somebody's own at any source stays too, however short.

### Where a credit came from

Each `Credited` lists every credit that was taken to be of that person (`SourceCredit`): whether its release was given as an edition or as evidence of recordings, the identifier of that release, and its place there. That includes credits without an identifier, credits of other classes, and editions that had no say in the result. What the merge does not go by, such as a credit's role, can be looked up by them.

`basis` says what credited the person in the class: the compatible editions, all of the editions, or the evidence of recordings. It is the editions for somebody whom both credit. The page asks the same releases what they did.

### On the page

`arrange` takes the merged credits, the titles, editions and recordings that they were merged from, and the words of the sources. It also takes who the album is by (`BandLineup`) and how the library knows each person (`PersonSignals`). It gives a `Page`: whoever leads, and headings with their entries, in order and in words. How many entries fit, what is folded and how a count is drawn are up to the client.

**Headings.** A class goes under one of seven, and empty ones are left out:

| Heading | Classes | |
|---|---|---|
| Performers | `player` | First |
| Writing | `writer` | First |
| Production and sound | `producer`, `recording`, `mixing`, `mastering` | First |
| Assistants | those same classes, for somebody whose every role in the class has the mark "assistant" or "second" | Later |
| Artwork | `artwork` | Later |
| Business | `business`, with executive producers | Later |
| Pressing | `pressing`, the work on one edition, such as its lacquer or its liner notes. Clients call it "This pressing" | Later |

No other class is shown. That includes `other`, which is what a source has no class for, such as thanks.

**Work on a pressing** is that of the album's own edition (`Counted::printed` in `credit_page.rs`): the release at MusicBrainz that it is matched to, and the edition at Discogs that this links to. Where either names anybody for it, what the other editions say of theirs does not count. These two count whatever their track lists are, as a listener may have more or fewer tracks. Where neither names anybody, the compatible editions vote as on any other class.

**Lead.** Whoever the album is by goes before the headings, with one entry for all that they did under the first three. `lineup_of` in `artist_links.rs` makes the `BandLineup` from what MusicBrainz said of the album's artists, and another source of memberships can fill it in as well. Somebody leads when any of the first three headings has them and either holds:

- They are an artist of the album, and known to be one person.
- They are a member of a group that is one, and their dates have them in it in the year that the album came out: they joined by then, if it is known when, and had not left, if it is known when. One of the two has to be known. Somebody who left at a time that nobody gives is not taken to have been there. Whoever was in it several times needs one of those to fit.

Guests, substitutes and those who were with a band on tour are no members here. A band itself never leads, nor does somebody who stands for nobody in particular. An entry of a member is marked `band_member` wherever it is, and so is that of one without any dates, who stays under the headings. Where nobody says when the album came out, nobody leads by their dates, and whoever is not known to have left is marked. The year is the first that the library's files, MusicBrainz's release or any of the editions gives (`Counted::first_year`), as the copy itself is often a later edition. A role that somebody has under two headings is there once, on the tracks of both.

**One entry for each person.** Somebody has one entry under a heading, whatever the number of classes. Whoever assisted on the recording and also mixed is under Assistants for the first and under Production and sound for the second. An assistant in a class that is not split, such as artwork, stays there. Two people of one name have an entry each, marked `same_name`. An entry also keeps the mark `placeholder`.

**A band and its members.** A band has no entry under Performers when all that is known is that it performed, and others with a name, who are neither a band nor a company, are on at least half of its tracks. Discogs's role "Band" says no more than that. When its tracks are not known, that is half of the album. It stays when it has a role of its own there, or when the others are on less than half of its tracks, as a guest or another band's members may be.

**Roles.** An entry has each role once, by class in the order of the table, and in a class by most tracks, then as editions print them, then by alphabet. Roles on the same tracks stay together. A role goes before each one that more editions print after it than before it, and the role that goes before most others comes first. Three editions can disagree in a circle, where each role goes before one other, and then the alphabet decides. When nobody says what somebody did, the class gives a word, such as "Performer", and the role is marked `implied`. Editions may agree that somebody assisted and each word it differently, so that no wording stands. The word is then "Assistant producer" or the like, under Assistants.

- **Which roles count.** The editions that credited the person vote. A role stands when at least half of them give it. A specific role also qualifies when at least two editions name it and they make up at least half of the editions that name any specific role: many print no more than "Performer". The evidence of recordings adds the specific roles that it names in a studio class. In any other class it names one only when no specific role of the editions stands. Editions that say on which tracks a role is vote among themselves first, so those that cannot say never outvote them.
- **Which marks count.** "Assistant", "additional" and the like are marks on a role. A role with other marks is another role: an assistant engineer who is also a second engineer has both. On each track, a set of marks stands when at least half of the editions with the role there give it. If none does, those that most give stand. To stand by its half, no mark at all takes more than that, as an edition that prints none says nothing against one that does. It can still be what most give: with two editions that print none, one "assistant" and one "second", the role is plain.
- **How they are worded.** Each source keeps a file of its words, as `ROLE_WORDS` in its crate, and `Words` reads them. A file says what the source's own roles mean: that "Written-By" is a writer, that "Co-Producer" has a step of its own, or that an "Assistant Engineer" is an engineer with a mark. What it does not list is printed as the source has it, in sentence case where that is safe, and has no mark, whatever it reads like. A file is refused when it gives marks to a type, or when two of its roles are printed alike and have other marks, as they are listed or with one mark more. A label that is written like a role with several marks more is not found. A mark that is a word of the label is not said again: a "Studio assistant" has the mark "assistant".
- **Words for one thing.** Spellings that always mean the same share a label in the source's file, as "Synth" and "Synthesizer" do, and "Remix" and "Remixed By". A word that only may mean the same gives way when the person has both (`LOOSE` in `page/roles.rs`): "Bass" to "Bass guitar", and "Voice" to "Vocals". The one that is kept has the tracks of both. Alone each stays as it is, since a "Bass" may be a double bass and a "Voice" a speaker.

**Tracks.** An entry has the tracks that the merge has somebody on in the classes under the heading (see "Scope"), each once, and their number is N in "N of M tracks". The whole album is every track. None means that it is not known which, and never the whole album. An entry may have tracks that none of its roles has: somebody is credited there, and nobody says for what. An album without tracks has an empty page.

A role has the tracks of every credit that gives it. For a role from an edition, these are kept within the tracks that the editions have the person on. So somebody who sings throughout by the recordings, and plays the piano on three tracks by the editions, has each role on its own tracks. When the editions cannot say which tracks the person is on, it is not known of any role from them. Three examples, on an album of four tracks:

| One edition | Another edition | The person | Cello |
|---|---|---|---|
| "Performer" on the album, "Cello" on the first track | "Cello" on the album | All four | All four |
| "Cello" on the album | "Cello" on the first track | All four | All four |
| "Cello" on tracks that it could not make out | The same | Not known | Not known |

A role from an edition that is only on other tracks than those is left out. One whose own tracks are not known is shown all the same, and counts for whether somebody only assisted.

**What it is given.** Callers give each edition once, by its identifier. What stores the documents of a source is to keep one for each. The order of editions, and of the people that one credits, then changes nothing. A copy that is the same changes nothing either. Copies of one identifier that differ are not supported. The merge picks one of them, and the printed order of roles may then depend on the order of what is given.

**What says so.** A role's `basis` is what it rests on, as for a person. It may be another than theirs: an edition credits somebody, and only the recordings say what they played.

**Order.** Each of these decides where the ones before leave two people equal:

- **What they did,** under two headings. Under Production and sound the highest role counts: producer; co-producer and additional producer; mixing; engineer; mastering; other technical work; and additional, second or assistant work. Under Performers it is whoever played, sang or had another part; then whoever only arranged, conducted, orchestrated or programmed; and then those of whom it is only known that they performed.
- **The most tracks.**
- **How well the library knows them.** The most albums by them or by a band of theirs come first. Among those without any, it is the most other albums that credit them. See "How the library knows somebody".
- **A portrait** before none.
- **The plain form of the name,** and then the person's keys.

Those who lead go by the most tracks and then by name.

### How the library knows somebody

`Connections` in `crates/ritornel-catalog/src/connections.rs` counts, for everybody on a page, the albums on the wall that are by them or by a band that they belong to, and the albums whose stored documents credit them. An album is by somebody when the tags of its artist have their MusicBrainz ID, or when the release that it is matched to says so. Memberships are those that MusicBrainz told of. Thanks and other credits without a class count for nothing.

Neither the album itself counts, nor any other by one of its artists, whether the library has them as one artist or their MusicBrainz ID says so. Otherwise the regular producer of a band would seem better known for each further album of that band.

No column has whom a document credits, so that is kept in memory, by the revisions of the documents of each album. Reading a page after the library has changed looks at those revisions and opens only the documents that are new. The first page after a start opens those of all matched albums. The albums of an artist are found by index. With 1,000 albums of nine documents each, that takes about 0.3 seconds once, and then 5 ms, or 14 ms after the library has changed (`library_signals_cost` in `crates/ritornel-engine`, in a release build on an Apple silicon Mac).

## How credits are fetched

Credits are a stage of [the reconciler](plugins.md#the-reconciler) (`apps/server/src/crediting.rs`), and [`needs`](plugins.md#what-is-still-needed) says what is left to ask. They are fetched only while online lookups are on (["Online lookups" in `docs/internals/identification.md`](identification.md#online-lookups)), so `enabled` of `providers.set`, `enabled = false` under `[lookups]` and `--no-lookups` stop it too.

**Each service has a switch,** there and in `providers.set`. With Discogs off it is not asked, with a token or without. With MusicBrainz off that is not, and Discogs is asked about the albums whose release MusicBrainz has told of before, by whichever reader, and about no other: that release names the editions. A switch is no reason to choose an album's editions again. A server that is built without the feature `discogs` asks MusicBrainz alone.

What is stored stays, and counts for an album for as long as its match stands, with lookups on or off.

**Which albums.** Those with a match in force: what a listener chose, or else what was attached and not refused. It goes by the release, or by the album where the match names no release. No service is asked about an album that is known only as that: MusicBrainz's release is what credits start from. A suggestion, a tie or nothing gets no credits. So an album whose match is demoted to a suggestion has none (see ["When a decision stands" in `docs/internals/identification.md`](identification.md#when-a-decision-stands)): until it is looked up again, or a listener accepts the suggestion, which needs no lookup. Two releases of the library with one match are one album here.

**What is asked, and in what order.** Each service is asked about one album after another, beside the other:

- **MusicBrainz, about the release that each album is matched to,** the album that is played most first, and of those played alike the one that came into the library last. What identifying the album or a choice by hand looked up already is stored as it is told, and is not asked for again.
- **Discogs, once MusicBrainz's release of the album is there,** and only with the listener's own token. The editions of an album are chosen first and then fetched. This never asks MusicBrainz: an album comes to it only once its release was asked about, and could be read. Albums on the wall without a cover go before the others here (`Credited::artless`), as Discogs may have one for them. An album for which a listener chose no cover counts as one that has it. Within each group the order is the same as for MusicBrainz, and what failed before comes after all that did not.

Whenever a match changes, it is looked at whether the album that is being asked about is still matched to that release. If it is not, what is under way is dropped, a list of several pages and a request that waits to be sent again included, and nothing more is asked about the album. What was stored stays.

### Choosing the editions

- **The linked one.** The first Discogs release that MusicBrainz links to and that is the same album comes first.
- **Others of its album.** The editions of its own master there are listed, or else those of the master that MusicBrainz links to. More are taken from that list: those that share the most of format, country and year with the linked release, or with the MusicBrainz release when no link is the same album. Of those that share as much, the oldest comes first. The two services name formats and countries otherwise, and a short list tells the common ones (`chosen_editions`).
- **Eight in all** (`MOST_EDITIONS`). Every Discogs release that is asked about for an album counts, a link that leads to another album, to nothing or to a reply that cannot be read included.
- **A link that was merged is one edition.** It goes by the ID that MusicBrainz links to, by which it was looked up and tested, and the page reads what was tested. Neither that ID nor the one that its document carries is taken from the list again, whether the link was of use or not. An edition from the list whose reply carries the ID of a link that turned out to be another album is left out of the choice as well, and no other is asked about in its place (`Linked`).
- **Without a list, the editions of the choice before stay.** A new reader may not be able to read the list, or the master may be gone. That says nothing against the editions that it named, so only a link that turns out to be another album is dropped.

**How many requests that is.** In one pass over what is left that nothing interrupts, an album takes one at MusicBrainz, and nine at Discogs: eight releases and a list, which takes one for each hundred editions. What failed is asked again with the list. Each request is sent again a few times by the client while the service is busy.

**The same album.** `is_same_album` checks a direct MusicBrainz link to a Discogs release with the Discogs tracks in place of the files. The [strict fit test](identification.md#the-fit-test) still applies to track count, titles, artists, placeholders and version notes. A live record cannot supply credits for a studio recording. Pressings can differ in timing, so `Policy::link_limits` uses the length allowances in `[fit.named]`. By default tracks may differ by up to 8 seconds and the last track may be any length when at least three tracks are compared. If only one side calls a track `(Live)` or names another version, a difference of more than 3 seconds still counts against the title, even on the last track. A length that either source omits says nothing against the link. The listener's files are left out of this comparison because the credits belong to the release and a local copy may be incomplete.

**A choice is stored once every edition in it is in,** with its basis: the versions of the readers of its release and of the editions, the library revision at which that release was stored, and what it leads to, which is the Discogs releases and masters that it links to and its format, country and year. An edition is in when it was found, is not there or cannot be read. One that failed for now is not, and is tried again by the usual rule (see "What comes of a request"). Until then the choice before stands, and what is shown is made from that. So what is stored in `credit_album` always is a whole set. It is stored only while its release still is at the revision that it was read at. Where another reply about that release came meanwhile, the editions are chosen again by that. The one thing that is taken out of a choice that stands is a release that turns out to be another album: at once, before the list is asked for, so the others stay when that fails. A choice that was cut off is worked out again from the documents, and takes one more list and no release twice. When the stored basis changes, the server checks direct links again, including those it previously rejected. A change to the fit rules alone leaves the stored choice in place. When only the revision is another, as after a listener has the same release looked up again, and it leads to the same as before, the choice stays without a request. One that is not whole any more is always made again: it is marked before anything is asked for, as a release that is read again may name another master.

**A choice counts when it is usable:** when every document that it names is stored, can be read, and is not another album, and each link that decided on it can be read. So one that is rightly empty does not outlive the document that says why. One function says so (`Stored::usable` in `crates/ritornel-engine/src/credit_sources.rs`). One that is not usable counts as no choice, and is work that is left.

**Nothing is chosen while MusicBrainz's document cannot be read,** or is not there. It names the editions, so Discogs is not asked about the album.

**While a new reader reads the same editions again,** some of them may be shown as the old reader read them and some as the new one did. Each is always its latest document that could be read, and no old document is kept to show them all by one reader.

### What comes of a request

| The service | Stored | Asked again |
|---|---|---|
| gives the release | What the reader took from it, in place of anything before | When the reader is another version |
| says that there is no such release or master | That there is none, or, where something was read before, only that it was asked | When the reader is another version |
| gives a reply that the reader cannot read, or one that is too large | That it cannot be read, or, where something was read before, only that it was asked. | When the reader is another version |
| asks for a cooldown longer than 20 seconds | Nothing | When the cooldown ends |
| does not answer, exhausts its retries, gives pages of a list that do not fit together, or fails in any other way | Nothing | After an hour |

**What could be read once is never given up for less.** Only another reply that can be read takes its place, for as long as it can still be read itself.

**Every reply is stored as it comes,** and what is left is worked out from what is stored. So a stop or a crash loses the one request that was under way, and at Discogs the list of the album that it was at.

**Failures and service waits.** A failure of one album is kept with its retry time, and the shared gate applies service waits across callers. Both survive a restart.

- An album that a service failed for is asked about again an hour later, after those that did not fail. One whose release was stored again meanwhile is asked about at once, as its editions go by that.
- After five operations in a row without a usable answer across all callers, the hub leaves that service alone for an hour. The other goes on. Replies that cannot be read count here too, as a service that is out of order may send any.
- When Discogs refuses the token (401 or 403), nothing more is sent to it until the server starts again. The log says so once, without the token. MusicBrainz goes on.

### What is stored

| Table in `library.db` | One row for | Holds |
|---|---|---|
| `credit_document` | A source, and a release that it was asked about or a master whose editions it could not list | What the reader took from the reply, as compressed JSON, that there is no such thing, or that the reply could not be read; the version of what made this, and of what asked last; the snapshot that was asked last; and when it was fetched |
| `credit_album` | A release that an album is matched to and a source, once documents of that source were chosen for it and all are in | What those documents are about, which of them is the linked release, and the basis of the choice |

- **By the source, and the services' IDs.** Two sources may each say something about one release, and each has its own choice for an album. Neither table names a release of the library. A rebuild of the catalog leaves both as they are, and copies of an album share them.
- **A release that the service has joined to another is stored under both IDs,** the one that was asked about and the one in the reply. So neither is asked about again. `arrange` wants each edition once, by the ID in the reply.
- **The stored format is its own** (`crates/ritornel-engine/src/credit_format.rs`). It is no type that a source is read into, so those may change. A document says its `format` and its `kind`, which is `release`, beside its `body`. What nothing reads is left out: the recording of a track, how a credit spells a qualifier, and any identifier of somebody after the first. The details below are the exception. A test has the bytes of one, and whoever changes them raises `FORMAT`.
- **Some details are kept beside the credits:** `barcode`; `media`, the format of each medium in order, `null` for one whose format the service does not state; `pictures`, each with its `address` at the service, `width`, `height` and whether it is the `primary` one; `labels`, each with its `name` and `catalogue_number`; `genres` and `styles`. MusicBrainz's reader fills in the first two, and Discogs's reader all but the barcode, with one of `media` for each line of its formats. The words are the service's. Labels, genres and styles are shown (see "Reading them"). No picture is fetched. `cover_keys` in the engine looks for a cover by `barcode`, `media` and `pictures`, but the server does not call it yet (["Which cover comes first" in `docs/internals/plugins.md`](plugins.md#which-cover-comes-first)). The rest was stored ahead of its use, because each release would have to be asked for again to add it later. A document without them reads as one that has none. A release that is too large to be stored with them is stored without any of them.
- **A choice says which of its documents is the linked release,** the one that MusicBrainz links to and that is the same album, by `"linked": true` beside its ID in `documents_json`. When none has it, no link led to the album, and all of them come from the list of a master. Only the linked one's pictures may be the album's cover.
- **Another version of a reader or of the format has the documents fetched again.** The version in both tables is both in one number (`version_of`). The old documents stay until then, and count while they can be read. Nothing is fetched again for its age.
- **A document that cannot be read any more is as if it had never been asked for.** It is no word that there is nothing. It is found when it is needed and asked for again, and whatever comes takes its place.
- **`snapshot` is for a source that reads a dated catalogue,** and says which state of it was asked last. It is not the one that a document is of, where a later one had less to say: the source would be asked about that for ever. It is empty for both services, which answer for today.
- **Nothing that is made from them is stored:** no merged credits and no page.

## Reading them

`albums.credits` reads the documents of one album, merges them with the titles that its tracks have now, and arranges the page. So a retag changes the page without a request. The call waits for no service. For its shape, see [`docs/internals/contract.md`](contract.md), "Identification calls".

**What counts:**

- **MusicBrainz's document,** as soon as it is there. It counts before the job has come to the album too, as when it was what the album was identified by, or with lookups off.
- **Discogs's editions of the choice that is stored,** when it is usable: every document that it names is stored, can be read, and is not another album by what the release links to now, and each link that decided on it can be read. They count each once, by the ID that Discogs has it by now. Of a choice that is not usable nothing counts, as a part of it could turn a vote. Only the services that are asked about by this build count, whatever else is stored. A choice is stored once all of it is in, so the page is MusicBrainz's alone until then and its rows change once and not eight times. Such a page has the five studio classes, and the work on the matched pressing. Mastering, artwork and business are about an edition, and are not filled without one (see "Classes").
- **What was stored before,** while a new version of a reader has it fetched again, and through any failure.

**How far each service is** (`crates/ritornel-contract/src/album_credits.rs`, `CreditState`) is one function of what is stored, of what each service may be asked, and of what is left to ask it (`AlbumProgress` in `apps/server/src/crediting/progress.rs`). The first line that holds is the state:

| When | State |
|---|---|
| Something that it said counts in the credits, whatever else holds | `fetched` |
| It has all been asked by the reader of now, or it is not asked for want of a switch or a token, and the last word was that there is nothing | `absent` |
| The same, and the last word was nothing that can be read | `unreadable` |
| Lookups are off, or its own switch is | `lookups_off` |
| It is Discogs, and there is no token | `no_token` |
| It is Discogs, and it refused the token | `token_refused` |
| It is Discogs, and MusicBrainz has failed, has nothing that can be read, or is switched off with nothing stored | `blocked` |
| It failed about the album or is left alone, and its hour is not over | `failed` |
| Otherwise | `waiting` |

What an older reader could not find or read is so no last word while the service can be asked again. A choice that is not usable is no word at all: it is waited for, and reading the page has it made again, with what is damaged asked for. What is asked, the state and the page go by one function whether it is (`Stored::usable`). An album that is matched to one of which no release is known is `absent` at each service that is asked, as nothing leads to it there. An album without a match has no services.

**Labels, genres and styles** (`Counted::details`) are each taken from the first release that has any: MusicBrainz's, then the edition that it links to, then the others with the tracks of the album in the order that they were chosen. They are not put together, as another pressing may be on another label.

**The pages of a service** are those of the releases behind an entry that is shown, or behind the labels, genres and styles: the editions whose vote put somebody there, and MusicBrainz's release where its credits did, or where it named a role or has them on more tracks. A service that was read and has no part in the page has none.

**An album in view goes first.** What is left to ask about it, of each service, goes before the rest of another album's editions, once the request under way is done (["Focus" in `docs/internals/plugins.md`](plugins.md#focus)). The other album goes on afterwards. What decides is what is left to ask, and not the state: an album with a page that a new reader has yet to read again goes first too, and one that waits for its hour does not. Reading `albums.credits` puts nothing first.

**Portraits.** An entry has the portrait of whoever it is about, where one is stored, and the others are looked for while the album is in view. Portraits take the room that the entries leave, so none is left out for a picture. Whom one is looked for is in ["People that an album credits" in `docs/internals/artwork.md`](artwork.md#people-that-an-album-credits). One that lands or goes is told by the word `credits`.

**Clients are told** by a `library` event of the word `credits` (`tell` in `apps/server/src/crediting.rs`). The stage keeps what clients know of each album: the last revision that changed any of its documents or its choice, and every state. Whatever differs is told, so a failure, a refused token, and an hour that begins or ends is told as a new document is, and so is an album that shares an edition with the one that was fetched. The word names no album, so whoever hears it reads the credits that they show again.

- When the answer for an album in view has changed, it is told at once.
- Any other change is told half a minute after the last word at the soonest (`TELL_EVERY`), and together with all that changed by then. The first word of a run comes no sooner either while more is being asked.

An album whose match changes has other credits too, and that is told as `identification`. When MusicBrainz says something else of what an artist is, who is in their group or who they are at Discogs, the write itself sends `credits` (`store_links` in `crates/ritornel-engine/src/artist_links.rs`).

**What it costs.** An album of 20 tracks, with 300 credits at MusicBrainz and 150 in each of eight editions, takes about 10 ms to read, merge and arrange in a release build on an Apple silicon Mac with mains power that was at other work too, and its 275 entries are 95 KB. With 6,000 credits in each of the nine, which no album is known to have, it is a little over half a second, and 1,529 of its 6,000 entries fit (`album_credits_cost` in `crates/ritornel-engine`). So nothing worked out is kept.

**How far each service is with all albums together** is told by `library.coverage` (["Coverage" in `docs/internals/contract.md`](contract.md#coverage)). It counts the same states without opening a document, so a damaged one counts as it was stored until the album's page is read. Then the document is asked for again, and a `providers` event tells of it.

## Where this differs from the published rules

The merge follows the rules in [`docs/HUB-SPEC.md`](https://github.com/ritornel/atlas/blob/main/docs/HUB-SPEC.md) of `ritornel/atlas`, which are written for a catalogue built from whole databases. Titles, the vote, acts and the classes of roles are the same but for what is listed here. The numbers are the sections there.

**Because the app reads replies about one album:**

- **One MusicBrainz release** is read, the one that the album is matched to, and not every release of its group (7, 13.2). A person who has studio credits only on another release of the group does not get MusicBrainz's name from there (9).
- **Eight Discogs editions** are read at most, and not all of a master's (13.2).
- **Links between the services' artists** are those that MusicBrainz was asked about for a picture (13.6). Somebody whom the two name differently, and of whom nothing was asked, is two people here.
- **Discogs's artists for nobody in particular** are known by four IDs: Various, Unknown Artist, No Artist and Traditional (8). Another one counts as a person.

**People and names:**

- **A name can join two sources' people,** by its plain form, be it the one that is printed most, one that is seldom printed or their own, for one album and under the conditions in "People". The published rules join by ID alone (13.6, 13.7).
- **A short form of a name** gives way to the person's own (13.7).
- **A name without a letter or digit names nobody.** Without an identifier, its credit is left out (13.3).
- **The name to print** is MusicBrainz's where it credits somebody with studio work, and that of the editions otherwise. The published rules take MusicBrainz's for whoever is in its part (9).
- **The mark `same_name`** is for two people under headings that are shown. In the published rules everybody in the result counts (9).
- **The most printed name** counts an edition's credit once for each of its roles, and not once in all (13.7).
- **Plain forms** differ for a few characters (4). Capitals are set aside by lower case and not by full case folding, a number in brackets is left out only in ASCII digits, and letters in a filled circle or square count as letters.

**Who is credited, and on what:**

- **MusicBrainz's people are added** to every studio class, and not only to one that has nobody else.
- **Mastering, artwork and business** are filled from editions that do not match, and from MusicBrainz, when no edition matches. The published rules leave them empty.
- **The whole album counts** in the vote on tracks, and what both services say of a person is put together.
- **A title that comes twice** is two tracks, and an edition that has it more or less often does not match. The published rules compare lists without repeats (5).
- **A band** gives way to its writers and performers only when it is known to be a group.

**Tracks of a Discogs edition:**

- **Tracks that cannot be made out** are not known. The published rules put such a credit on the whole album (13.3). An edition that cannot say which tracks has no vote on them, and does not outvote others on roles.
- **The track list** is the lines that Discogs calls tracks, and not those with a position (13.3).
- **Positions** are read differently in four cases (13.4):
  - The word "and" separates positions, as a comma does.
  - A side also has the lines with a hyphen after its letter, such as `A-I`. Digits after the letter count in ASCII or raised form only.
  - A range with a hyphen, such as `A1-A4`, needs the position of a line at both ends. `A-B` is not read.
  - A range is not read when several lines have the position at one of its ends.

**Classes of Discogs's roles (13.5):**

- **"Band"** is a player, and has no class in the published rules.
- **An "Other"** goes by its detail only where the whole of it is a role that is known (`phrase` in `PATTERNS`): business, photography or an assistant of the studio, as in `Other [Management]`. Any other note stays hidden, such as `Other [In The Band Photo]`. The published rules go by any detail that mentions an executive, a photo or publicity, and by no other.
- **An assistant producer** or "Production Assistant" is in the class `producer`, and so under Assistants, and not in `business`.
- **A "co-ordinator"** is a coordinator.

**Roles on the page:**

- **Details in brackets** can be marks, such as "assistant" or "additional", and the editions vote on them. The published rules leave them out (15.1).
- **Attributes at MusicBrainz** can be marks too, and each instrument or voice is a role of its own (15.2).
- **A specific role needs fewer editions:** two are enough when they are half of those that name any specific role (15.5).
- **MusicBrainz names roles** beside those of the editions. The published rules never take roles from the other source (15.5).
- **General words,** such as "Performer", are left out beside a specific role (15.5).

**What is not shown:**

- **The edition that a listener owns** has a say of its own over the work on its pressing alone, and none over mastering, artwork and business (15.6). The editions vote on those as on the rest.
- **An entry has 50 roles** at most, and a page has a limit in size. What is left out is counted.

Two identifiers that were joined by name are not given to clients as a pair.

## Decisions

- **Evidence kind and not provider.** Another source of editions can join without a change to the rule.
- **One release of recording evidence.** Several would repeat each other's recordings, so a name could be counted once for each. One is all that is asked for.
- **Half of the editions that fill a class, not of all.** Many editions print no producer. That is no evidence against the ones who are named.
- **Evidence of recordings adds, and does not only fill.** A sleeve often names the guests and not the band's members. A class that has one guest is not a class that is known.
- **A band is only told from a person by what is verified.** Somebody's own album credits them beside session players, and nothing in its releases says that they are no band. So without word of it, an act stays.
- **A name joins people only when it can mean one person.** Two artists with one name are common, so a name that a third key shares joins nobody.
- **People are joined before the vote.** Joined afterwards, one person would have two votes and two scopes, and a band could lose titles to its own credit from another source.
- **Track credits do not widen by themselves.** A listener would read a whole-album credit as covering every track. Only evidence that says the whole album makes it that.
- **An unreadable edition keeps nothing else waiting.** The others are most of what there is to show, and asking again would bring the same reply.
- **Pages of a list that do not fit together are asked for again.** Each could be read, and the list may only have changed between two of them.
- **No service waits for the other.** Discogs is asked about an album as soon as its release is there, and not once every album has one. Each has a pace of its own, so that costs MusicBrainz nothing.
- **Sources have an order.** Where two have a document about the release of an album, the first in `CREDIT_SOURCES` counts, and not the first by name. That is the order in which their editions are read too.
- **What was stored counts without its source.** One that is switched off, or that this version does not know any more, may not be asked. What it said is evidence all the same, after that of those that are known (`MatchEvidence::sources`).
- **The page is arranged in one place.** A client that sorted or worded credits itself would soon differ from the others.
- **An unknown role is printed, not guessed at.** An odd word is better than a wrong one. Only a file or a change of capitals alters what a source says.
- **Tracks are places and not a count.** A caption says that somebody is on three tracks, and a listener may ask which, and what they did on each.

## Known limits

- An answer has 512 KiB at most, its track IDs included, and an entry 50 roles. What is left out is counted. Whoever is last under the last headings goes first. An album of more than some 12,000 tracks has no entries at all.
- Of the roles of one person in one class, two hundred at most are put in the order that most editions print them in. The others follow as they are first printed.
- Reading an album's credits reads every standing decision by hand, as those go by files. Only the files of the album itself are looked up.
- Two albums may be matched to the two IDs of one release that MusicBrainz has merged. When a new reader cannot read what one of the IDs gives, that album keeps the document that it had, and may show other editions than the other until the next reader.
- A document is never deleted, also when no album is matched to its release any more.
- An edition that the service refuses each time with another status than 404, 401 or 403 keeps the choice that it is in from being stored. The album has the editions of the choice before, or none when there was none. It is asked for each hour.
- Something that is sent in the place of a reply for a while, as JSON and with status 200, marks up to five releases as unreadable each hour, until the reader is another version. None that was read before is lost by it.

- Titles that differ only in a note without a version share a plain form, as `Interlude (Part 1)` and `Interlude (Part 2)` do. Where both lists have as many of them, they are paired in order, whatever their notes say. Where an edition has only one of two, a credit on it is shown on both.
- A version after a dash, as in `Relay - Live`, is part of the title and not a version.
- Two people with one name are taken for one when each of two sources names only one of them.
- An edition's credit with several roles counts once for each role when the most printed name is chosen.
- Capitals are set aside by lower case and not by full case folding. Nine old Cyrillic letterforms, such as the rounded `ᲀ`, do not match the ordinary letter in names and titles. Cherokee letters match each other in either case, but take another place in the alphabet, which can decide between two titles that are equally near.
- A number in brackets after a name is left out only in ASCII digits.
- Evidence of recordings from a second release or a second source is not used.
- An edition that credits somebody on tracks the provider could not make out has no say in which tracks they are on.
- A band whose members nobody names has no entry under Performers once guests are on half of its tracks.
- An act that is not known to be a group stays among the writers beside its members, until MusicBrainz was asked what it is.
- The two services may word one role differently, as "Writer" and "Composer". Somebody whom both credit has both.
- Whoever is in a band at MusicBrainz without any dates does not lead, and is only marked as a member. Neither does anybody before MusicBrainz was asked about the album's artist.
- A band whose first year is known only by a later edition has its members of that year lead.
- Two people who are as well placed can change places when a portrait of one lands, or when an album comes into the library.
- Marks are read in English only, with a few abbreviations. In another language the plain role is printed.
- How a credit spells an instrument there, such as "second violin" for a violin, is not used.
- A class that a source has wrong is wrong on the page too. A role that no pattern of its reader knows counts as a player's.
