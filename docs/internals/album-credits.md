# Album credits

The merge turns what online sources say about an album's releases into one list of credits: who, in which class of work, and on which of the listener's tracks. It is pure logic in `crates/ritornel-domain/src/credits/`. `crates/ritornel-engine/src/album_credits.rs` turns what a provider returns into the evidence it reads. `arrange`, in the `page` folder there, turns the result into what an album's page shows. A hub fetches what they need in the background and stores it (`apps/server/src/crediting.rs`, `crates/ritornel-catalog/src/credit_store.rs`), and nothing shows it yet. See [`docs/internals/plugins.md`](plugins.md), "Credits", for the providers, and [`docs/internals/identification.md`](identification.md) for how a release is found to be the album.

## How it works

`merge` takes the titles of the listener's tracks, in order, a list of editions, and at most one release that is evidence of recordings. A source declares which of the two it gives. Each is a `Release`, with an identifier, a track list, the album's artists, and credits. The scheme of the identifier tells one source from another, and what a scheme is called changes nothing.

### Evidence

- **Editions** say what was printed. Each is one vote, on the track list it has.
- **Recordings** say who made them, whatever an edition prints. A reader gives each relationship once, and puts one to a recording, or to a work that is performed, on every track that holds it. The merge relies on that. A release is set aside before anything else when none of its titles is matched to one of the listener's, so it does not say who is who either. Titles are also matched by place in lists of one length (see "Titles"), so an unrelated release with as many titles is not set aside, and its credits count.
- **An edition is its identifier.** Of two copies with one identifier, one is kept. Which one depends on what they say and not on the order that they say it in, nor on the order of the editions. All that they say is compared, also acts without an identifier. What somebody did, which the merge does not go by, decides only between two that are otherwise the same.

### Titles

Editions spell titles differently, so titles are compared in a plain form (`normalise`): letters, digits and `_`, without case, accents, a leading "the", a featured artist, or notes in brackets. A note that names a version is kept apart, so `Relay (Live)` is `relay|live` and never the same as `Relay`. A remix keeps its whole note, because an album may have several.

`match_titles` pairs the listener's titles with those of a list: first the same titles, then spellings at least 0.8 alike, and then, in lists of one length, titles in the same place. The likeness is Ratcliff and Obershelp's, by shared blocks of characters. It is not the likeness that identification uses, which has lengths to go by as well.

An edition is *compatible* when every title of both lists is paired.

These are the rules that [ritornel/atlas](https://github.com/ritornel/atlas) publishes for its credits, and a test runs that repository's cases of them (`fixtures/credits/`).

### People

A person is known by a `Key`: their identifier, or the plain form of their own name when the source gives none. A name without a letter or digit as it is written, such as `_` or `&`, names nobody: it joins no keys, and a credit with such a name and no identifier is left out. Two people with one name stay two. `Identities` settles which keys are one person before anything is counted, so the rule treats them as it treats one identifier. It joins keys in two cases:

- **A name within one source of editions.** Editions leave the identifier out of some credits. Such a credit is given to the person of that source who has the name, when exactly one person with an identifier has it. Their own name and the names printed for them count, in every credit that the source's releases give, whatever its class.
- **A person that two sources name.** Sources seldom give each other's identifiers. Two keys are joined when exactly those two have a name, they come from different sources, and at least one is an identifier. Names are the same when their plain form is, so "Ada Quill-Farrow" is "Áda Quíll Farrow", and "A. Quill" is not "Ada Quill". A key's name in a source is the one it prints most for them, and the artists that a release is credited to count as well as the people in its credits. Two identifiers of one service are never joined. The person keeps both keys.

### Classes

The studio classes are producer, writer, player, recording and mixing. Any other class is about one edition, such as its mastering or artwork, and so is a class that the merge does not know. For each class, `class_credits` works in this order:

1. The compatible editions vote. Whoever at least half of those that fill the class credit is kept.
2. Writers from evidence of recordings are added, and an act may give way to them (see below).
3. A studio class that still names nobody is filled by a vote of every edition, where at least two must agree.
4. One that still names nobody takes the evidence of recordings.

Classes outside the studio stop after the first step.

An *act* is an artist that a release credits the album to by identifier. One with only a name may be somebody else, and takes no part in what follows. Editions often credit a song to the band, where evidence of its recording names the members who wrote it. An act gives up the titles that those writers cover, and is left out if it has no title left. An act that the evidence of recordings credits as a writer too keeps its titles.

Some artists stand for nobody in particular, such as MusicBrainz's "[traditional]". The reader of a source marks its own (`Contributor::placeholder`). They are credited like anybody, and are marked `placeholder`. They never count as naming somebody, so they do not keep a class from being filled, and an act does not give way to them.

### Scope

A credit is on the whole album (`Scope::Album`) or on tracks (`Scope::Tracks`):

- Editions that credit a person on the whole album say nothing about which tracks. If any edition names tracks, the person is on those that at least half of such editions give.
- When no track has half, the person is kept with no tracks. That is not the whole album, and not the same as no credit.
- A credit on tracks that the source could not make out has no tracks (`Scope::Tracks` of none). The person counts as credited by that edition, and the edition does not vote on which tracks. If no edition names a track, the person is kept with none.
- A credit on tracks never becomes one on the whole album, even when it is on all of them.
- A person that both kinds of evidence credit keeps the scope that the editions give.

Scopes are given as the listener's tracks. Two tracks whose titles are the same in plain form share their credits.

### Names

`same_name` marks people who share a printed name with somebody else on the album.

The name to print is the one printed most often, or the first by alphabet of several. Evidence of recordings that credits the person with studio work names them before editions do.

### Where a credit came from

Each `Credited` lists every credit that was taken to be of that person (`SourceCredit`): whether its release was given as an edition or as evidence of recordings, the identifier of that release, and its place there. That includes credits without an identifier, credits of other classes, and editions that had no say in the result. What the merge does not go by, such as a credit's role, can be looked up by them.

`basis` says what credited the person in the class: the compatible editions, all of the editions, or the evidence of recordings. The page asks the same releases what they did.

### On the page

`arrange` takes the merged credits, the titles, editions and recordings that they were merged from, and the words of the sources. It gives a `Page`: headings with their entries, in order and in words. How many entries fit, what is folded and how a count is drawn are up to the client.

**Headings.** A class goes under one of seven, and empty ones are left out:

| Heading | Classes | |
|---|---|---|
| Performers | `player` | First |
| Writing | `writer` | First |
| Production and sound | `producer`, `recording`, `mixing`, `mastering` | First |
| Assistants | those same classes, for somebody whose every role in the class has the mark "assistant" | Later |
| Artwork | `artwork` | Later |
| Business | `business`, with executive producers | Later |
| This pressing | `pressing`, with liner notes | Later |

No other class is shown. That includes `other`, which is what a source has no class for, such as thanks.

**One entry for each person.** Somebody has one entry under a heading, whatever the number of classes. Whoever assisted on the recording and also mixed is under Assistants for the first and under Production and sound for the second. An assistant in a class that is not split, such as artwork, stays there. Two people of one name have an entry each, marked `same_name`. An entry also keeps the mark `placeholder`.

**Roles.** An entry has each role once, by class in the order of the table, and in a class by most tracks, then as editions print them, then by alphabet. Roles on the same tracks stay together. A role goes before each one that more editions print after it than before it, and the role that goes before most others comes first. Three editions can disagree in a circle, where each role goes before one other, and then the alphabet decides. When nobody says what somebody did, the class gives a word, such as "Performer".

- **Which roles count.** The editions that credited the person vote. A role stands when at least half of them give it. A specific role also qualifies when at least two editions name it and they make up at least half of the editions that name any specific role: many print no more than "Performer". When no specific role stands, the evidence of recordings may name one. Editions that say on which tracks a role is vote among themselves first, so those that cannot say never outvote them.
- **Which marks count.** "Assistant", "additional" and the like are marks on a role. A role with other marks is another role: an assistant engineer who is also a second engineer has both. On each track, a set of marks stands when at least half of the editions with the role there give it. If none does, those that most give stand. To stand by its half, no mark at all takes more than that, as an edition that prints none says nothing against one that does. It can still be what most give: with two editions that print none, one "assistant" and one "second", the role is plain.
- **How they are worded.** Each source keeps a file of its words, as `ROLE_WORDS` in its crate, and `Words` reads them. A file says what the source's own roles mean: that "Written-By" is a writer, that "Co-Producer" has a step of its own, or that an "Assistant Engineer" is an engineer with a mark. What it does not list is printed as the source has it, in sentence case where that is safe, and has no mark, whatever it reads like. A file is refused when it gives marks to a type, or when two of its roles are printed alike and have other marks, as they are listed or with one mark more. A label that is written like a role with several marks more is not found.

**Tracks.** An entry has the tracks that the merge has somebody on in the classes under the heading (see "Scope"), each once, and their number is N in "N of M tracks". The whole album is every track. None means that it is not known which, and never the whole album. An entry may have tracks that none of its roles has: somebody is credited there, and nobody says for what. An album without tracks has an empty page.

A role has the tracks of every credit that gives it, within those that the merge has the person on. When it is not known which tracks the person is on, it is not known of any of their roles. Three examples, on an album of four tracks:

| One edition | Another edition | The person | Cello |
|---|---|---|---|
| "Performer" on the album, "Cello" on the first track | "Cello" on the album | All four | All four |
| "Cello" on the album | "Cello" on the first track | The first | The first |
| "Cello" on the album | "Cello" on tracks that it could not make out | Not known | Not known |

A role that is only on other tracks than the person's is left out. One whose own tracks are not known is shown all the same, and counts for whether somebody only assisted.

**What it is given.** Callers give each edition once, by its identifier. What stores the documents of a source is to keep one for each. The order of editions, and of the people that one credits, then changes nothing. A copy that is the same changes nothing either. Copies of one identifier that differ are not supported. The merge picks one of them, and the printed order of roles may then depend on the order of what is given.

**What says so.** A role's `basis` is what it rests on, as for a person. It may be another than theirs: an edition credits somebody, and only the recordings say what they played.

**Order.** Under Production and sound, the highest role comes first: producer; co-producer and additional producer; mixing; engineer; mastering; other technical work; and additional, second or assistant work. Everywhere, the most tracks come next, then the plain form of the name, and then the person's keys.

## How credits are fetched

A job of the kind `credits` fetches them, beside the one that identifies albums, and shares its machinery (`apps/server/src/lookup_job.rs`). Like that one, it is only there while online lookups are on (["Online lookups" in `docs/internals/identification.md`](identification.md#online-lookups)), so `enabled = false` under `[lookups]` and `--no-lookups` stop it too.

**Each service has a switch.** With `discogs = false` there, Discogs is not asked, with a token or without. With `musicbrainz = false` MusicBrainz is not, and Discogs is asked about the albums whose release MusicBrainz has told of before, by whichever reader, and about no other: that release names the editions. A switch is no reason to choose an album's editions again. A server that is built without the feature `discogs` asks MusicBrainz alone.

What is stored stays, and counts for an album for as long as its match stands, with lookups on or off.

**Which albums.** Those with a match in force: what a listener chose, or else what was attached and not refused. It goes by the release, or by the album where the match names no release. No service is asked about an album that is known only as that: MusicBrainz's release is what credits start from. A suggestion, a tie or nothing gets no credits. So an album whose match is demoted to a suggestion has none (see ["When a decision stands" in `docs/internals/identification.md`](identification.md#when-a-decision-stands)): until it is looked up again, or a listener accepts the suggestion, which needs no lookup. Two releases of the library with one match are one album here.

**What is asked, and in what order:**

1. **MusicBrainz, about the release that each album is matched to,** the album that is played most first, and of those played alike the one that came into the library last. What identifying the album or a choice by hand looked up already is stored as it is told, and is not asked for again.
2. **Discogs, once no album is left for MusicBrainz,** and only with the listener's own token. The editions of an album are chosen first and then fetched. This never asks MusicBrainz: an album comes to it only once its release was asked about, and could be read.

Whenever a match changes, the job looks at whether the album that it asks about is still matched to that release. If it is not, what is under way is dropped, a list of several pages and a request that waits to be sent again included, and nothing more is asked about the album. What was stored stays.

### Choosing the editions

- **The linked one.** The first Discogs release that MusicBrainz links to and that is the same album comes first.
- **Others of its album.** The editions of its own master there are listed, or else those of the master that MusicBrainz links to. More are taken from that list: those that share the most of format, country and year with the linked release, or with the MusicBrainz release when no link is the same album. Of those that share as much, the oldest comes first. The two services name formats and countries otherwise, and a short list tells the common ones (`chosen_editions`).
- **Eight in all** (`MOST_EDITIONS`). Every Discogs release that is asked about for an album counts, a link that leads to another album, to nothing or to a reply that cannot be read included.
- **A link that was merged is one edition.** It goes by the ID that MusicBrainz links to, by which it was looked up and tested, and the page reads what was tested. Neither that ID nor the one that its document carries is taken from the list again, whether the link was of use or not. An edition from the list whose reply carries the ID of a link that turned out to be another album is left out of the choice as well, and no other is asked about in its place (`Linked`).
- **Without a list, the editions of the choice before stay.** A new reader may not be able to read the list, or the master may be gone. That says nothing against the editions that it named, so only a link that turns out to be another album is dropped.

**How many requests that is.** In one pass over what is left that nothing interrupts, an album takes one at MusicBrainz, and nine at Discogs: eight releases and a list, which takes one for each hundred editions. A job may be at work for longer than the hour that a failure or a service is left alone for. What failed is then asked again by the same job, with the list, once after each such rest. Each request is sent again a few times by the client while the service is busy.

**The same album.** A linked release has to pass the fit test that files have to pass (["The fit test" in `docs/internals/identification.md`](identification.md#the-fit-test)), with the Discogs release in the place of the files (`is_same_album`). MusicBrainz says beside the title that a record is live or a remix, and Discogs in it. Both count, so a live record is not linked to a studio one. A length that either leaves out says nothing against it. The limits are those that a release chosen by hand is compared by. The files are not compared themselves, as what is fetched belongs to the release and not to one copy of it, which may miss a track today.

**A choice is stored once every edition in it is in,** with its basis: the versions of the readers of its release and of the editions, the library revision at which that release was stored, and what it leads to, which is the Discogs releases and masters that it links to and its format, country and year. An edition is in when it was found, is not there or cannot be read. One that failed for now is not, and is tried again by the usual rule (see "What comes of a request"). Until then the choice before stands, and what is shown is made from that. So what is stored in `credit_album` always is a whole set. The one thing that is taken out of a choice that stands is a release that turns out to be another album: at once, before the list is asked for, so the others stay when that fails. A choice that was cut off is worked out again from the documents, and takes one more list and no release twice. It is made again under any other basis. When only the revision is another, as after a listener has the same release looked up again, and it leads to the same as before, the choice stays without a request. One that is not whole any more is always made again: it is marked before anything is asked for, as a release that is read again may name another master.

**A choice counts when it is usable:** when every document that it names is stored and can be read. One function says so (`Stored::usable` in `crates/ritornel-engine/src/credit_sources.rs`). One that is not usable counts as no choice, and is work that is left.

**Nothing is chosen while MusicBrainz's document cannot be read,** or is not there. It names the editions, so Discogs is not asked about the album.

**While a new reader reads the same editions again,** some of them may be shown as the old reader read them and some as the new one did. Each is always its latest document that could be read, and no old document is kept to show them all by one reader.

### What comes of a request

| The service | Stored | Asked again |
|---|---|---|
| gives the release | What the reader took from it, in place of anything before | When the reader is another version |
| says that there is no such release or master | That there is none, or, where something was read before, only that it was asked | When the reader is another version |
| gives a reply that the reader cannot read, or one that is too large | That it cannot be read, or, where something was read before, only that it was asked. The job names it. | When the reader is another version |
| does not answer, is busy, gives pages of a list that do not fit together, or fails in any other way | Nothing | After an hour |

**What could be read once is never given up for less.** Only another reply that can be read takes its place, for as long as it can still be read itself.

**Every reply is stored as it comes,** and what is left is worked out from what is stored. So a job that is cancelled, or cut off by a stop or a crash, loses the one request that was under way, and at Discogs the list of the album that it was at.

**Failures** are remembered for as long as the server runs, and not by the job (`Trouble`):

- An album that a service failed for is listed by the job, once, by what it failed for last, and asked about again an hour later, after those that did not fail. A job that a stop or a crash cut off is finished by the next run of the server, and lists and counts only what failed in that run.
- After five requests in a row without a usable answer, a service is left alone for an hour. The other goes on, and the job says why as it ends. Replies that cannot be read count here too, as a service that is out of order may send any.
- When Discogs refuses the token (401 or 403), nothing more is sent to it until the server starts again. The job and the log say so once, without the token. MusicBrainz goes on.

A job ends once nothing can be asked now. **A job is made for new work alone.** What failed is tried again each hour without one (`try_again`), so an outage of a day leaves one job and not one for each hour. The same goes for all that a service is to be asked which was left alone, until it gives a usable answer. Then a job says how far the rest is. A job that a listener cancelled is followed by another after the hour.

### What is stored

| Table in `library.db` | One row for | Holds |
|---|---|---|
| `credit_document` | A source, and a release that it was asked about or a master whose editions it could not list | What the reader took from the reply, as compressed JSON, that there is no such thing, or that the reply could not be read; the version of what made this, and of what asked last; the snapshot that was asked last; and when it was fetched |
| `credit_album` | A release that an album is matched to and a source, once documents of that source were chosen for it and all are in | What those documents are about, which of them is the linked release, and the basis of the choice |

- **By the source, and the services' IDs.** Two sources may each say something about one release, and each has its own choice for an album. Neither table names a release of the library. A rebuild of the catalog leaves both as they are, and copies of an album share them.
- **A release that the service has joined to another is stored under both IDs,** the one that was asked about and the one in the reply. So neither is asked about again. `arrange` wants each edition once, by the ID in the reply.
- **The stored format is its own** (`crates/ritornel-engine/src/credit_format.rs`). It is no type that a source is read into, so those may change. A document says its `format` and its `kind`, which is `release`, beside its `body`. What nothing reads is left out: the recording of a track, how a credit spells a qualifier, and any identifier of somebody after the first. The details below are the exception. A test has the bytes of one, and whoever changes them raises `FORMAT`.
- **Some details are kept ahead of their use, and nothing reads them yet:** `barcode`; `media`, the format of each medium in order, `null` for one whose format the service does not state; `pictures`, each with its `address` at the service, `width`, `height` and whether it is the `primary` one; `labels`, each with its `name` and `catalogue_number`; `genres` and `styles`. MusicBrainz's reader fills in the first two, and Discogs's reader all but the barcode, with one of `media` for each line of its formats. The words are the service's. No picture is fetched. They are stored now because each release would have to be asked for again to add them later. A document without them reads as one that has none. A release that is too large to be stored with them is stored without any of them.
- **A choice says which of its documents is the linked release,** the one that MusicBrainz links to and that is the same album, by `"linked": true` beside its ID in `documents_json`. When none has it, no link led to the album, and all of them come from the list of a master. Nothing reads this yet either.
- **Another version of a reader or of the format has the documents fetched again.** The version in both tables is both in one number (`version_of`). The old documents stay until then, and count while they can be read. Nothing is fetched again for its age.
- **A document that cannot be read any more is as if it had never been asked for.** It is no word that there is nothing. The job finds it when it needs it and asks again, and whatever comes takes its place.
- **`snapshot` is for a source that reads a dated catalogue,** and says which state of it was asked last. It is not the one that a document is of, where a later one had less to say: the source would be asked about that for ever. It is empty for both services, which answer for today.
- **Nothing that is made from them is stored:** no merged credits and no page.

## Decisions

- **Evidence kind and not provider.** Another source of editions can join without a change to the rule.
- **One release of recording evidence.** Several would repeat each other's recordings, so a name could be counted once for each. One is all that is asked for.
- **Half of the editions that fill a class, not of all.** Many editions print no producer. That is no evidence against the ones who are named.
- **A name joins people only when it can mean one person.** Two artists with one name are common, so a name that a third key shares joins nobody.
- **People are joined before the vote.** Joined afterwards, one person would have two votes and two scopes, and a band could lose titles to its own credit from another source.
- **Track credits do not widen.** A listener would read a whole-album credit as covering every track.
- **An unreadable edition keeps nothing else waiting.** The others are most of what there is to show, and asking again would bring the same reply.
- **Pages of a list that do not fit together are asked for again.** Each could be read, and the list may only have changed between two of them.
- **MusicBrainz first, for every album.** One request gives an album credits, where Discogs takes some nine, at one a second.
- **The page is arranged in one place.** A client that sorted or worded credits itself would soon differ from the others.
- **An unknown role is printed, not guessed at.** An odd word is better than a wrong one. Only a file or a change of capitals alters what a source says.
- **Tracks are places and not a count.** A caption says that somebody is on three tracks, and a listener may ask which, and what they did on each.

## Known limits

- Two albums may be matched to the two IDs of one release that MusicBrainz has merged. When a new reader cannot read what one of the IDs gives, that album keeps the document that it had, and may show other editions than the other until the next reader.
- A document is never deleted, also when no album is matched to its release any more.
- An edition that the service refuses each time with another status than 404, 401 or 403 keeps the choice that it is in from being stored. The album has the editions of the choice before, or none when there was none. It is asked for each hour.
- Something that is sent in the place of a reply for a while, as JSON and with status 200, marks up to five releases as unreadable each hour, until the reader is another version. None that was read before is lost by it.

- Titles that differ only in a note without a version share a plain form, as `Interlude (Part 1)` and `Interlude (Part 2)` do. A credit on one is shown on both.
- A version after a dash, as in `Relay - Live`, is part of the title and not a version.
- Two people with one name are taken for one when each of two sources names only one of them.
- An edition's credit with several roles counts once for each role when the most printed name is chosen.
- Capitals are set aside by lower case and not by full case folding. Nine old Cyrillic letterforms, such as the rounded `ᲀ`, do not match the ordinary letter in names and titles. Cherokee letters match each other in either case, but take another place in the alphabet, which can decide between two titles that are equally near.
- A number in brackets after a name is left out only in ASCII digits.
- Evidence of recordings from a second release or a second source is not used.
- An edition that credits somebody on tracks the provider could not make out has no say in which tracks they are on.
- A person on some tracks in an edition and on others in evidence of recordings is shown on the edition's alone. This includes a band that both credit as a writer.
- The page does not single out the line-up, as nothing says who was a member when. Nor does it order people by how much of the library they are on.
- Marks are read in English only, with a few abbreviations. In another language the plain role is printed.
- How a credit spells an instrument there, such as "second violin" for a violin, is not used.
- A class that a source has wrong is wrong on the page too. A role that no pattern of its reader knows counts as a player's.
