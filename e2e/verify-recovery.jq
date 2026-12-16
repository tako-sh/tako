# A fresh process for each role and exactly one new writer on the original volume.
keys == ($before | keys) and
(to_entries | all(.value.started != $before[.key].started)) and
(if has("redis") then
  .redis.volume as $new | $before.redis.volume as $old |
  $new.owner == $old.owner and
  $new.starts[:-1] == $old.starts and
  ($new.starts | unique | length) == (($old.starts | length) + 1)
else true end)
