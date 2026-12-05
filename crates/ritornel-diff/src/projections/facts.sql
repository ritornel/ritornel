CREATE TEMP VIEW expected_source_item_facts AS
WITH claims AS (
    SELECT revision_id,extractor_version,mc.rev,scope,field AS name,value,ordinal,kind,0 AS ident
    FROM metadata_claim mc JOIN metadata_source ms ON ms.id=mc.metadata_source_id
    WHERE kind IN ('file_tags','inferred')
    UNION ALL
    SELECT revision_id,extractor_version,ic.rev,scope,namespace,value,ordinal,kind,1
    FROM identifier_claim ic JOIN metadata_source ms ON ms.id=ic.metadata_source_id
    WHERE kind IN ('file_tags','inferred')
)
SELECT revision_id,min(extractor_version) AS extractor_version,
       json_group_array(json_object('identifier',json(iif(ident,'true','false')),
           'scope',CASE scope WHEN 'recording' THEN 'Recording' WHEN 'track_appearance' THEN 'TrackAppearance'
               WHEN 'release' THEN 'Release' WHEN 'release_group' THEN 'ReleaseGroup' WHEN 'artist' THEN 'Artist' END,
           'name',name,'value',value,'ordinal',ordinal,'source',iif(kind='inferred','Inferred','FileTags'))) AS claims_json,
       max(ident AND substr(name,1,3)='mb_') AS has_mbid,
       max(NOT ident AND name='original_date' AND value GLOB '[12][0-9][0-9][0-9]*') AS has_original_date_year,
       max(rev) AS rev
FROM claims GROUP BY revision_id;
