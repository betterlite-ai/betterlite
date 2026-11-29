#!/usr/bin/env bash
name=
kind=lib
for ((i = 1; i <= ${#}; i++)); do
  case ${!i} in
    --crate-name)
      next=$((i + 1))
      name=${!next}
      ;;
    --test) kind="test" ;;
    *) ;;
  esac
done
# betterlite-server's tests build alone: beside three light builds they ran the 16 GB runner out of memory 8 times from 11-28 13:38 (runs 46150624618, 46208233789)
solo=/tmp/betterlite-solo-rustc.lock
# the builds that peak over 4 GB at four jobs (11-23), so a 16 GB runner builds one of them at a time; each takes the shared lock first, the same order everywhere
case ${name}:${kind} in
  betterlite_server:test)
    exec flock --exclusive "${solo}" "${@}"
    ;;
  betterlite_core:test | betterlite_logging:test | betterlite_db:test | betterlite_guardrails:test | betterlite_config:test | betterlite_openai:test | betterlite_oracle:test | betterlite_oracle:lib | betterlite_config:lib | betterlite_server:lib)
    exec flock --shared "${solo}" flock /tmp/betterlite-heavy-rustc.lock "${@}"
    ;;
  *) ;;
esac
exec flock --shared "${solo}" "${@}"
