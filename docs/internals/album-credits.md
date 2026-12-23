# Album credits

The merge turns what online sources say about an album's releases into one list of credits: who, in which class of work, and on which of the listener's tracks. It is pure logic in `crates/ritornel-domain/src/credits/`. `crates/ritornel-engine/src/album_credits.rs` turns what a provider returns into the evidence it reads. Nothing in the server calls either yet. See [`docs/internals/plugins.md`](plugins.md), "Credits", for the providers, and [`docs/internals/identification.md`](identification.md) for how a release is found to be the album.

## How it works

`merge` takes the titles of the listener's tracks, in order, a list of editions, and at most one release that is evidence of recordings. A source declares which of the two it gives. Each is a `Release`, with an identifier, a track list, the album's artists, and credits. The scheme of the identifier tells one source from another, and what a scheme is called changes nothing.

### Evidence

- **Editions** say what was printed. Each is one vote, on the track list it has.
- **Recordings** say who made them, whatever an edition prints. A reader gives each relationship once, and puts one to a recording, or to a work that is performed, on every track that holds it. The merge relies on that. A release is set aside before anything else when none of its titles is matched to one of the listener's, so it does not say who is who either. Titles are also matched by place in lists of one length (see "Titles"), so an unrelated release with as many titles is not set aside, and its credits count.
- **An edition is its identifier.** Of two copies with one identifier, one is kept. Which one depends on what they say and not on the order that they say it in, nor on the order of the editions. All that they say is compared, also acts without an identifier.

### Titles

Editions spell titles differently, so titles are compared in a plain form (`normalise`): letters, digits and `_`, without case, accents, a leading "the", a featured artist, or notes in brackets. A note that names a version is kept apart, so `Relay (Live)` is `relay|live` and never the same as `Relay`. A remix keeps its whole note, because an album may have several.

`match_titles` pairs the listener's titles with those of a list: first the same titles, then spellings at least 0.8 alike, and then, in lists of one length, titles in the same place. The likeness is Ratcliff and Obershelp's, by shared blocks of characters. It is not the likeness that identification uses, which has lengths to go by as well.

An edition is *compatible* when every title of both lists is paired.

### People

A person is known by a `Key`: their identifier, or the plain form of their own name when the source gives none. A name without a letter or digit as it is written, such as `_` or `&`, names nobody: it joins no keys, and a credit with such a name and no identifier is left out. Two people with one name stay two. `Identities` settles which keys are one person before anything is counted, so the rule treats them as it treats one identifier. It joins keys in two cases:

- **A name within one source of editions.** Editions leave the identifier out of some credits. Such a credit is given to the person of that source who has the name, when exactly one person with an identifier has it. Their own name and the names printed for them count, in every credit that the source's releases give, whatever its class.
- **A person that two sources name.** Sources seldom give each other's identifiers. Two keys are joined when exactly those two have a name, they come from different sources, and at least one is an identifier. A key's name in a source is the one it prints most for them, and the artists that a release is credited to count as well as the people in its credits. Two identifiers of one service are never joined. The person keeps both keys.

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

Each `Credited` lists every credit that was taken to be of that person (`SourceCredit`): whether its release was given as an edition or as evidence of recordings, the identifier of that release, and its place there. That includes credits without an identifier, credits of other classes, and editions that had no say in the result. What the merge leaves out of a credit, such as its role, can be looked up by them.

## Decisions

- **Evidence kind and not provider.** Another source of editions can join without a change to the rule.
- **One release of recording evidence.** Several would repeat each other's recordings, so a name could be counted once for each. One is all that is asked for.
- **Half of the editions that fill a class, not of all.** Many editions print no producer. That is no evidence against the ones who are named.
- **A name joins people only when it can mean one person.** Two artists with one name are common, so a name that a third key shares joins nobody.
- **People are joined before the vote.** Joined afterwards, one person would have two votes and two scopes, and a band could lose titles to its own credit from another source.
- **Track credits do not widen.** A listener would read a whole-album credit as covering every track.

## Known limits

- Titles that differ only in a note without a version share a plain form, as `Interlude (Part 1)` and `Interlude (Part 2)` do. A credit on one is shown on both.
- A version after a dash, as in `Relay - Live`, is part of the title and not a version.
- Two people with one name are taken for one when each of two sources names only one of them.
- An edition's credit with several roles counts once for each role when the most printed name is chosen.
- Capitals are set aside by lower case and not by full case folding. Nine old Cyrillic letterforms, such as the rounded `ᲀ`, do not match the ordinary letter in names and titles. Cherokee letters match each other in either case, but take another place in the alphabet, which can decide between two titles that are equally near.
- A number in brackets after a name is left out only in ASCII digits.
- Evidence of recordings from a second release or a second source is not used.
- An edition that credits somebody on tracks the provider could not make out has no say in which tracks they are on.
- A person on some tracks in an edition and on others in evidence of recordings is shown on the edition's alone. This includes a band that both credit as a writer.
